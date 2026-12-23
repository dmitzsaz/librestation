//! Streaming H1 estimate at three frequencies per band. Only relative,
//! coherence-gated levels leave the capture process. No audio history.
use crate::{AssistantState, Maind};
use ls_ipc::room::{Observation, Profile};
use serde::Deserialize;
use serde_json::{json, Value};
use std::f64::consts::TAU;
use std::sync::Arc;

#[derive(Deserialize)]
struct Request {
    epoch: u64,
    profile: Profile,
}

impl Maind {
    pub(super) fn request_room(&self, data: Value) {
        let Some(status) = &self.voice_status else {
            return;
        };
        let request = serde_json::from_value::<Request>(data)
            .ok()
            .filter(|r| r.profile.valid())
            .map(|r| (r.epoch, Arc::new(r.profile)));
        status.lock().unwrap().room = request;
    }

    pub(super) fn update_room(&mut self) {
        if !self.cfg.voice.room_analysis {
            return;
        }
        let Some(status) = &self.voice_status else {
            return;
        };
        let volume = self.volume.state();
        let mut s = status.lock().unwrap();
        let ready = s.running
            && self.music.playing
            && !self.mic_muted
            && !volume.muted
            && volume.level > 0
            && self.ringing_since().is_none()
            && self.ring.assistant() == AssistantState::Idle;
        let rate = if s.running { s.capture_rate } else { 0 };
        let capture = (rate, ready, s.capture_gaps);
        let sample = s.observation.take();
        if self.room_capture != Some(capture) {
            // Wait for a new epoch on every capture gap or availability change.
            s.room = None;
            drop(s);
            let map = &self.cfg.voice.map;
            let params = json!({"rate":rate,"mics":map.mics.len(),
                "refs":map.speakers.len(),"ready":ready});
            self.room_capture = self
                .mediad
                .notify("room.capture", params)
                .ok()
                .map(|_| capture);
        } else if !ready {
            s.room = None;
        } else if let Some(sample) =
            sample.filter(|v| s.room.as_ref().is_some_and(|(id, _)| *id == v.epoch))
        {
            drop(s);
            let _ = self.mediad.notify("room.sample", json!(sample));
        }
    }
}

const N: usize = 1024;
const RATIO: usize = 12;
const DECIMATOR_GAIN: f64 = RATIO.pow(3) as f64;
const WINDOWS: usize = 96; // 12.288 seconds at 8 kHz
const CHANNELS: usize = 9; // one low-frequency reference and up to eight microphones

// Require energy in at least a quarter of the windows. A single loud
// transient can otherwise give almost perfect coherence on its own.
const MIN_POWER: f64 = (N * N) as f64 * (3. / 16.) * 1e-9;

#[derive(Default, Clone, Copy)]
struct Cross {
    power: f64,
    real: f64,
    imag: f64,
}

struct Bin {
    cos: f64,
    sin: f64,
    previous: [f64; CHANNELS],
    older: [f64; CHANNELS],
    sums: [Cross; CHANNELS],
    occupied: usize,
}
impl Bin {
    fn new(index: usize) -> Self {
        let (sin, cos) = (TAU * index as f64 / N as f64).sin_cos();
        Self {
            cos,
            sin,
            previous: [0.; CHANNELS],
            older: [0.; CHANNELS],
            sums: Default::default(),
            occupied: 0,
        }
    }

    fn push(&mut self, frame: &[f64; CHANNELS]) {
        for (c, &x) in frame.iter().enumerate() {
            let v = x + 2. * self.cos * self.previous[c] - self.older[c];
            self.older[c] = self.previous[c];
            self.previous[c] = v;
        }
    }

    fn finish(&mut self, clipped: bool) {
        if !clipped {
            self.accumulate();
        }
        self.previous.fill(0.);
        self.older.fill(0.);
    }

    fn accumulate(&mut self) {
        let complex = |i: usize| {
            (
                self.previous[i] - self.cos * self.older[i],
                self.sin * self.older[i],
            )
        };
        let (rx, ix) = complex(0);
        if rx * rx + ix * ix >= MIN_POWER {
            self.occupied += 1;
        }
        for (c, s) in self.sums.iter_mut().enumerate() {
            let (r, i) = complex(c);
            s.power += r * r + i * i;
            s.real += rx * r + ix * i;
            s.imag += rx * i - ix * r;
        }
    }

    fn level(&self, mic: usize, min_coherence: f64) -> Option<f64> {
        let x = self.sums[0].power;
        let s = self.sums[mic];
        // Hann-windowed reference must have usable power in this bin.
        let threshold = WINDOWS as f64 * MIN_POWER;
        let xy = s.real * s.real + s.imag * s.imag;
        if self.occupied < WINDOWS / 4
            || x < threshold
            || s.power <= 0.
            || xy < min_coherence * x * s.power
        {
            return None;
        }
        let db = 10. * (xy / (x * x)).log10();
        db.is_finite().then_some(db)
    }
}

pub struct Analyzer {
    pub epoch: u64,
    profile: Arc<Profile>,
    hann: [f64; N],
    bins: Vec<[Bin; 3]>,
    // Three cascaded moving sums suppress aliases. Store their delays by slot.
    delay: [[[f64; CHANNELS]; 3]; RATIO],
    sum: [[f64; CHANNELS]; 3],
    pos: usize,
    windows: usize,
    clipped: bool,
}

impl Analyzer {
    pub fn new(epoch: u64, p: Arc<Profile>, rate: u32, mics: usize, refs: usize) -> Option<Self> {
        if !p.valid() || !p.supports_capture(rate, mics, refs) {
            return None;
        }
        let bins = p
            .center_bins
            .iter()
            .map(|&k| {
                let side = ((k * 9 + 50) / 100).max(2);
                [k - side, k, k + side].map(Bin::new)
            })
            .collect();
        Some(Self {
            epoch,
            profile: p,
            // Normalize all three stages once, after 12:1 decimation.
            hann: std::array::from_fn(|i| {
                (0.5 - 0.5 * (TAU * i as f64 / N as f64).cos()) / DECIMATOR_GAIN
            }),
            bins,
            delay: [[[0.; CHANNELS]; 3]; RATIO],
            sum: [[0.; CHANNELS]; 3],
            pos: 0,
            windows: 0,
            clipped: false,
        })
    }

    // One framer block is 3072 capture frames, exactly 1/4 window.
    pub fn push(&mut self, m: &[f32], s: &[f32], mics: usize, refs: usize) -> Option<Observation> {
        let count = self.profile.microphones.len() + 1;
        let [a, b] = self.profile.bass_references;
        for (mic, spk) in m.chunks_exact(mics).zip(s.chunks_exact(refs)) {
            let mut x = [0.; CHANNELS];
            x[0] = (spk[a] as f64 + spk[b] as f64) * 0.5;
            self.clipped |= spk[a].abs() >= 0.9999 || spk[b].abs() >= 0.9999;
            for (dest, &channel) in x[1..].iter_mut().zip(&self.profile.microphones) {
                *dest = mic[channel] as f64;
                self.clipped |= dest.abs() >= 0.9999;
            }
            let at = self.pos % RATIO;
            for (delay, sum) in self.delay[at].iter_mut().zip(&mut self.sum) {
                for (i, sample) in x.iter_mut().enumerate() {
                    sum[i] += *sample - delay[i];
                    delay[i] = *sample;
                    *sample = sum[i];
                }
            }
            self.pos += 1;
            if at + 1 != RATIO {
                continue;
            }
            let w = self.hann[self.pos / RATIO - 1];
            for v in &mut x {
                *v *= w
            }
            for bin in self.bins.iter_mut().flatten() {
                bin.push(&x);
            }
            if self.pos < RATIO * N {
                continue;
            }
            self.pos = 0;
            self.windows += 1;
            for bin in self.bins.iter_mut().flatten() {
                bin.finish(self.clipped)
            }
            self.clipped = false;
            if self.windows == WINDOWS {
                self.windows = 0;
                let excess = self
                    .bins
                    .iter_mut()
                    .map(|band| {
                        let mut votes = Vec::with_capacity(count);
                        let [left, mid, right] = &*band;
                        for c in 1..count {
                            let level = |b: &Bin| b.level(c, self.profile.min_coherence);
                            if let (Some(l), Some(x), Some(r)) =
                                (level(left), level(mid), level(right))
                            {
                                votes.push(x - 0.5 * (l + r));
                            }
                        }
                        for bin in band {
                            bin.sums.fill(Cross::default());
                            bin.occupied = 0;
                        }
                        if votes.len() <= (count - 1) / 2 {
                            return None;
                        }
                        votes.sort_by(f64::total_cmp);
                        Some((votes[votes.len() / 2] + votes[(votes.len() - 1) / 2]) * 0.5)
                    })
                    .collect();
                return Some(Observation {
                    epoch: self.epoch,
                    excess,
                });
            }
        }
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn a_single_transient_or_clipped_windows_cannot_train_a_band() {
        let mut bin = Bin::new(37);
        for i in 0..WINDOWS {
            for n in 0..N {
                let x = (TAU * 37. * n as f64 / N as f64).sin();
                bin.push(&[x; CHANNELS]);
            }
            bin.finish(i != 0);
        }
        assert_eq!(bin.occupied, 1);
        assert!(bin.level(1, 0.7).is_none());
    }

    #[test]
    fn only_a_coherent_local_peak_is_reported() {
        let mut p: Profile = serde_json::from_str(ls_ipc::room::ORION).unwrap();
        p.center_bins = vec![22, 37];
        let p = Arc::new(p);
        assert!(Analyzer::new(1, p.clone(), 96000, 6, 4).is_none());
        let mut analysis = Analyzer::new(7, p, 96000, 6, 7).unwrap();
        let mut m = Vec::new();
        let mut s = Vec::new();
        for n in 0..N * RATIO {
            let t = TAU * n as f64 / (N * RATIO) as f64;
            let peak = 0.1 * (t * 22.).sin();
            // A coherent second band below the power floor checks decimator gain.
            let faint = 1e-5 * ((t * 34.).sin() + (t * 37.).sin() + (t * 40.).sin());
            let x = 0.1 * ((t * 20.).sin() + (t * 24.).sin()) + peak + faint;
            m.extend([(x + peak) as f32; 6]);
            s.extend([0., 0., 0., x as f32, x as f32, 0., 0.]);
        }
        let mut report = None;
        for _ in 0..WINDOWS {
            report = analysis.push(&m, &s, 6, 7);
        }
        let report = report.unwrap();
        assert_eq!(report.epoch, 7);
        assert!((report.excess[0].unwrap() - 6.02).abs() < 0.1);
        assert!(report.excess[1].is_none());
    }
}
