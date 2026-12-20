//! Two independent streaming models and one decision per wake word.
//! Scores can peak on different frames. Keep 160 ms of evidence, never
//! across a gap, and apply the refractory period only to accepted pairs.

use super::{Detection, MicroWakeWord};
use std::collections::VecDeque;
use std::path::Path;

#[derive(Default, Debug, Copy, Clone)]
pub struct Scores {
    pub omni: f32,
    pub bnr: f32,
}

#[derive(Default, Debug, Copy, Clone)]
struct ExtraCutoffs {
    playback: Option<f32>,
    paired: Option<f32>,
}

impl Scores {
    fn merge(&mut self, other: Self) {
        self.omni = self.omni.max(other.omni);
        self.bnr = self.bnr.max(other.bnr);
    }

    fn accepts(
        self,
        cutoff: f32,
        dual: bool,
        playback: bool,
        speaking: bool,
        extra: ExtraCutoffs,
    ) -> bool {
        if !dual {
            return self.omni > cutoff;
        }
        if speaking {
            return self.omni > cutoff && self.bnr > cutoff;
        }
        // Music can depress both scores. Relax the BNR threshold only when
        // Omni agrees within 160 ms. A high Omni peak alone can be residual echo.
        let music = playback
            && extra
                .playback
                .is_some_and(|c| self.bnr > c && self.omni >= (c - 0.05).max(0.85));
        // A marginal hit in both planes is useful even in quiet. Keep the
        // asymmetric 0.993 / 0.948 music false positive outside this path.
        let paired = extra
            .paired
            .is_some_and(|c| self.omni > c && self.bnr > c && (self.omni - self.bnr).abs() <= 0.03);
        music
            || paired
            || (self.bnr > cutoff && self.omni >= cutoff * 0.75)
            || (self.omni > cutoff && (!playback || self.bnr >= cutoff * 0.99))
    }
}

#[derive(Default)]
struct Evidence {
    recent: VecDeque<(u64, Scores)>,
    samples: u64,
    ready: u64,
    playback: bool,
    speaking: bool,
}

impl Evidence {
    fn push(&mut self, n: usize, score: Scores, playback: bool, speaking: bool) -> Scores {
        // Never re-evaluate a rejected TTS peak with the music/quiet rules.
        if self.playback != playback || self.speaking != speaking {
            self.recent.clear();
            self.playback = playback;
            self.speaking = speaking;
        }
        self.samples += n as u64;
        // Continue feeding both networks during hold-off, but never report
        // those frames as misses or carry them across the end of hold-off.
        if self.samples < self.ready {
            return Scores::default();
        }
        self.recent.push_back((self.samples, score));
        while self
            .recent
            .front()
            .is_some_and(|(t, _)| self.samples - t > 160 * 16)
        {
            self.recent.pop_front();
        }
        let mut peaks = Scores::default();
        for (_, s) in &self.recent {
            peaks.merge(*s);
        }
        peaks
    }
}

pub struct Detector {
    omni: MicroWakeWord,
    bnr: Option<MicroWakeWord>,
    dual: bool,
    evidence: Evidence,
    refractory: u64,
    extra: ExtraCutoffs,
}

impl Detector {
    pub fn load(
        path: &Path,
        dual: bool,
        cutoff: Option<f32>,
        refractory_ms: u64,
    ) -> Result<Self, String> {
        let mut omni = MicroWakeWord::load(path)?;
        if let Some(c) = cutoff {
            omni.cutoff = c;
        }
        let bnr = dual.then(|| MicroWakeWord::load(path)).transpose()?;
        Ok(Self {
            omni,
            bnr,
            dual: false,
            evidence: Evidence::default(),
            refractory: refractory_ms.saturating_mul(16),
            extra: ExtraCutoffs::default(),
        })
    }

    /// Optional paired BNR threshold. Ignore invalid or stricter overrides.
    pub fn set_playback_cutoff(&mut self, cutoff: Option<f32>) {
        self.extra.playback = cutoff.filter(|&c| (0.90..self.cutoff()).contains(&c));
    }

    /// Optional threshold for closely matching Omni and BNR scores outside TTS.
    pub fn set_paired_cutoff(&mut self, cutoff: Option<f32>) {
        self.extra.paired = cutoff.filter(|&c| (0.90..self.cutoff()).contains(&c));
    }

    pub fn word(&self) -> &str {
        &self.omni.word
    }
    pub fn cutoff(&self) -> f32 {
        self.omni.cutoff
    }

    pub fn reset(&mut self) -> Result<(), String> {
        self.evidence = Evidence::default();
        self.omni.reset()?;
        if let Some(b) = &mut self.bnr {
            b.reset()?;
        }
        self.dual = false;
        Ok(())
    }

    /// Synchronous 16 kHz planes. An empty second plane selects legacy mono.
    pub fn feed(
        &mut self,
        omni: &[i16],
        bnr: &[i16],
        playback: bool,
        speaking: bool,
    ) -> Result<(Scores, Option<Detection>), String> {
        let dual = self.bnr.is_some() && !bnr.is_empty() && omni.len() == bnr.len();
        if self.dual != dual {
            self.evidence.recent.clear();
            if let Some(b) = &mut self.bnr {
                b.reset()?;
            }
            self.dual = dual;
        }
        self.omni.feed(omni)?;
        let mut score = Scores {
            omni: self.omni.take_peak(),
            bnr: 0.0,
        };
        if let Some(b) = self.bnr.as_mut().filter(|_| dual) {
            b.feed(bnr)?;
            score.bnr = b.take_peak();
        }
        let peaks = self.evidence.push(omni.len(), score, playback, speaking);
        if self.evidence.samples >= self.evidence.ready
            && peaks.accepts(self.cutoff(), dual, playback, speaking, self.extra)
        {
            self.evidence.ready = self.evidence.samples.saturating_add(self.refractory);
            self.evidence.recent.clear();
            return Ok((
                peaks,
                Some(Detection {
                    word: self.word().to_owned(),
                    probability: peaks.omni.max(peaks.bnr),
                }),
            ));
        }
        Ok((peaks, None))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    const MUSIC: ExtraCutoffs = ExtraCutoffs {
        playback: Some(0.95),
        paired: None,
    };
    const ORION: ExtraCutoffs = ExtraCutoffs {
        paired: Some(0.93),
        ..MUSIC
    };

    #[test]
    fn paired_cutoff_only_for_close_dual_peaks_outside_tts() {
        for (playback, omni, bnr) in [(false, 0.950, 0.950), (true, 0.943, 0.939)] {
            let s = Scores { omni, bnr };
            assert!(!s.accepts(0.98, true, playback, false, MUSIC));
            assert!(s.accepts(0.98, true, playback, false, ORION));
            assert!(!s.accepts(0.98, false, playback, false, ORION));
            assert!(!s.accepts(0.98, true, playback, true, ORION));
        }
        for (omni, bnr) in [(0.9926, 0.9484), (0.943, 0.929), (0.742, 0.788)] {
            assert!(!Scores { omni, bnr }.accepts(0.98, true, true, false, ORION));
        }
    }

    #[test]
    fn refractory_frames_are_neither_misses_nor_future_hits() {
        let mut e = Evidence {
            ready: 1024,
            ..Default::default()
        };
        let high = Scores {
            omni: 0.996,
            bnr: 0.996,
        };
        assert_eq!(e.push(512, high, false, false).omni, 0.);
        assert_eq!(e.push(512, Scores::default(), false, false).omni, 0.);
        assert!(e
            .push(512, high, false, false)
            .accepts(0.98, true, false, false, ORION));
    }

    #[test]
    fn music_wants_corroboration_and_tts_wants_two_hits() {
        let rescued = Scores {
            omni: 0.9207,
            bnr: 0.9824,
        };
        let false_hit = Scores {
            omni: 0.9926,
            bnr: 0.9484,
        };
        assert!(rescued.accepts(0.98, true, true, false, MUSIC));
        assert!(!rescued.accepts(0.98, true, true, true, MUSIC));
        assert!(!false_hit.accepts(0.98, true, true, false, MUSIC));
        assert!(false_hit.accepts(0.98, true, false, false, MUSIC));
        assert!(false_hit.accepts(0.98, false, true, false, MUSIC));
        assert!(!Scores {
            omni: 0.98,
            bnr: 0.98
        }
        .accepts(0.98, true, false, false, MUSIC));
        assert!(Scores {
            omni: 0.99,
            bnr: 0.99
        }
        .accepts(0.98, true, true, true, MUSIC));
    }
    #[test]
    fn marginal_pair_only_wakes_during_music() {
        let pair = Scores {
            omni: 0.952,
            bnr: 0.965,
        };
        assert!(pair.accepts(0.98, true, true, false, MUSIC));
        assert!(!pair.accepts(0.98, true, true, false, ExtraCutoffs::default()));
        assert!(!pair.accepts(0.98, true, false, false, MUSIC));
        assert!(!pair.accepts(0.98, true, true, true, MUSIC));
        assert!(!pair.accepts(0.98, false, true, false, MUSIC));
        assert!(!Scores {
            omni: 0.64,
            bnr: 0.965
        }
        .accepts(0.98, true, true, false, MUSIC));
        assert!(!Scores {
            omni: 0.941,
            bnr: 0.884
        }
        .accepts(0.98, true, true, false, MUSIC));
    }

    #[test]
    fn speech_cannot_leak_into_music_decision() {
        let mut e = Evidence::default();
        e.push(
            512,
            Scores {
                omni: 0.952,
                bnr: 0.965,
            },
            true,
            true,
        );
        let after = e.push(512, Scores::default(), true, false);
        assert!(!after.accepts(0.98, true, true, false, MUSIC));
        e.push(
            512,
            Scores {
                omni: 0.995,
                bnr: 0.05,
            },
            true,
            false,
        );
        let quiet = e.push(512, Scores::default(), false, false);
        assert!(!quiet.accepts(0.98, true, false, false, MUSIC));
    }

    #[test]
    fn alignment_expires() {
        let mut e = Evidence::default();
        e.push(
            512,
            Scores {
                omni: 0.90,
                bnr: 0.,
            },
            true,
            false,
        );
        let b = Scores {
            omni: 0.0,
            bnr: 0.99,
        };
        assert!(e
            .push(512, b, true, false)
            .accepts(0.98, true, true, false, MUSIC));
        assert!(!e
            .push(2560, b, true, false)
            .accepts(0.98, true, true, false, MUSIC));
    }
}
