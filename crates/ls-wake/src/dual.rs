//! Two independent streaming models and one decision per wake word.
//! Scores can peak on different frames. Keep 160 ms of evidence, never
//! across a gap, and apply the refractory period only to accepted pairs.

mod background;
mod verifier;

use super::{Detection, MicroWakeWord};
use background::Background;
use std::collections::VecDeque;
use std::path::Path;
use verifier::Verifier;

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

    fn paired(self, cutoff: Option<f32>) -> bool {
        cutoff
            .is_some_and(|c| self.omni > c && self.bnr > c && (self.omni - self.bnr).abs() <= 0.03)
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
        music
            || self.paired(extra.paired)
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
    /// Two strong Omni observations at least one 32 ms block apart can
    /// stand on their own, regardless of how the caller pronounces the word.
    fn sustained(&self, cutoff: f32) -> bool {
        let mut strong = self.recent.iter().filter(|(_, s)| s.omni > cutoff);
        let Some((first, _)) = strong.next() else {
            return false;
        };
        strong.any(|(t, _)| t - first >= 512)
    }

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
    quiet_paired_cutoff: Option<f32>,
    background: Background,
    background_margin_db: f32,
    verifier: Option<Verifier>,
    verification: Option<f32>,
    overlap_logit: Option<f32>,
}

impl Detector {
    pub fn load(
        path: &Path,
        dual: bool,
        cutoff: Option<f32>,
        refractory_ms: u64,
    ) -> Result<Self, String> {
        let (mut omni, bytes) = MicroWakeWord::load_with_bytes(path)?;
        let verifier = if dual {
            Verifier::load(path, &bytes).unwrap_or_else(|e| {
                log::warn!("{}: ignoring wake verifier: {e}", path.display());
                None
            })
        } else {
            None
        };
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
            quiet_paired_cutoff: None,
            background: Background::default(),
            background_margin_db: 0.,
            verifier,
            verification: None,
            overlap_logit: None,
        })
    }

    pub fn has_verifier(&self) -> bool {
        self.verifier.is_some()
    }

    pub fn has_overlap_verifier(&self) -> bool {
        self.verifier.as_ref().is_some_and(Verifier::has_overlap)
    }

    /// Logit of the optional speech-mixture classifier for this block.
    pub fn overlap_logit(&self) -> Option<f32> {
        self.overlap_logit
    }

    /// Word classifier logit, only present on frames checked by the verifier.
    pub fn verification(&self) -> Option<f32> {
        self.verification
    }

    /// Optional paired BNR threshold. Ignore invalid or stricter overrides.
    pub fn set_playback_cutoff(&mut self, cutoff: Option<f32>) {
        self.extra.playback = cutoff.filter(|&c| (0.90..self.cutoff()).contains(&c));
    }

    /// Optional threshold for closely matching Omni and BNR scores outside TTS.
    pub fn set_paired_cutoff(&mut self, cutoff: Option<f32>) {
        self.extra.paired = cutoff.filter(|&c| (0.90..self.cutoff()).contains(&c));
    }

    /// Calibrated per model. Never lower the playback or assistant-speech thresholds.
    pub fn set_quiet_paired_cutoff(&mut self, cutoff: Option<f32>) {
        self.quiet_paired_cutoff = cutoff.filter(|&c| (0.80..self.cutoff()).contains(&c));
    }

    /// Minimum rise above sustained external audio for unamplified Orion input.
    pub fn set_background_margin_db(&mut self, db: f32) {
        self.background_margin_db = db.clamp(0., 12.);
        self.background.clear();
    }

    pub fn word(&self) -> &str {
        &self.omni.word
    }
    pub fn cutoff(&self) -> f32 {
        self.omni.cutoff
    }

    /// The current candidate passed the score rules but failed room contrast.
    pub fn background_rejected(&self) -> bool {
        self.background.blocked
    }

    pub fn reset(&mut self) -> Result<(), String> {
        self.evidence = Evidence::default();
        self.background.clear();
        if let Some(v) = &mut self.verifier {
            v.clear();
        }
        self.verification = None;
        self.overlap_logit = None;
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
        let room = dual && !playback && !speaking;
        let music = dual && playback && !speaking && self.extra.playback.is_some();
        self.verification = None;
        self.overlap_logit = None;
        if let Some(v) = &mut self.verifier {
            if (!room && !music) || playback != self.evidence.playback {
                v.clear();
            }
        }
        if let Some(v) = self.verifier.as_mut().filter(|_| room) {
            self.omni.feed_observing(omni, |frame| v.push(frame))?;
        } else {
            self.omni.feed(omni)?;
        }
        let mut score = Scores {
            omni: self.omni.take_peak(),
            bnr: 0.0,
        };
        if let Some(b) = self.bnr.as_mut().filter(|_| dual) {
            if let Some(v) = self.verifier.as_mut().filter(|_| music) {
                b.feed_observing(bnr, |frame| v.push(frame))?;
            } else {
                b.feed(bnr)?;
            }
            score.bnr = b.take_peak();
        }
        let peaks = self.evidence.push(omni.len(), score, playback, speaking);
        let regular = peaks.accepts(self.cutoff(), dual, playback, speaking, self.extra);
        let accepted = if room {
            self.room_accepts(omni, peaks, regular) || self.overlap_accepts(peaks)
        } else {
            self.background.clear();
            // During playback keep every existing path. Only admit an
            // additional pair with a convincing match on the BNR channel.
            regular || (music && peaks.bnr > 0.88 && peaks.omni >= 0.72 && self.verify(4.))
        };
        if accepted && self.evidence.samples >= self.evidence.ready {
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

    fn verify(&mut self, minimum: f32) -> bool {
        self.verification = self.verifier.as_ref().and_then(Verifier::score);
        self.verification.is_some_and(|x| x >= minimum)
    }

    /// Two simultaneous voices can suppress the streaming model's mean
    /// probability. Only the dedicated speech-mixture classifier can confirm
    /// these low scores. Never run this path for mono, playback or TTS.
    fn overlap_accepts(&mut self, peaks: Scores) -> bool {
        if self.background_margin_db <= 0.
            || self.quiet_paired_cutoff.is_none()
            || !peaks.paired(Some(0.05))
        {
            return false;
        }
        let minimum = if peaks.paired(Some(0.10)) { 10. } else { 12. };
        self.overlap_logit = self.verifier.as_ref().and_then(Verifier::overlap_score);
        if self.overlap_logit.is_some_and(|x| x >= minimum) {
            self.background.blocked = false;
            return true;
        }
        false
    }

    fn room_accepts(&mut self, omni: &[i16], peaks: Scores, regular: bool) -> bool {
        let peak = peaks.omni.max(peaks.bnr);
        let mut isolated = false;
        let mut weak = false;
        if self.background_margin_db > 0. {
            self.background.feed(omni);
            // Only a full quiet baseline can promote a weak pair. Do not
            // latch a background veto before a regular candidate arrives.
            let quiet_pair = peaks.paired(self.quiet_paired_cutoff);
            let extra = self.verifier.is_some() && self.quiet_paired_cutoff.is_some();
            if !regular && (quiet_pair || (extra && peaks.paired(Some(0.40)))) {
                isolated = self.background.isolated_word(self.background_margin_db);
                weak = !quiet_pair;
            }
            // Latch the contrast decision. A louder sound after a rejected
            // peak must never turn it into a hit. Independent word evidence
            // can still arrive within the existing 160 ms alignment window.
            if !self
                .background
                .allows(peak, regular || isolated, self.background_margin_db)
            {
                // A caller can be quieter than a video playing a second ago.
                // Require a close pair AND a strong word match in this case.
                // A sustained peak alone may be speech from the video.
                if (quiet_pair || (regular && peaks.paired(Some(0.90)))) && self.verify(6.) {
                    self.background.blocked = false;
                    log::info!(
                        "wake verified over background omni={:.3} bnr={:.3}",
                        peaks.omni,
                        peaks.bnr
                    );
                    return true;
                }
                return false;
            }
        } else {
            self.background.clear();
            if !regular {
                return false;
            }
        }
        // Version 1 logits were calibrated on multiple voices. Strong,
        // sustained evidence from the original detector is sufficient.
        let accepted = if self.verifier.is_none() || self.evidence.sustained(self.cutoff()) {
            true
        } else if weak {
            self.verify(3.)
        } else if peak > self.cutoff() {
            self.verify(-3.)
        } else if isolated {
            self.verify(-1.)
        } else {
            self.verify(0.)
        };
        if accepted && isolated {
            log::info!(
                "wake isolated word omni={:.3} bnr={:.3}",
                peaks.omni,
                peaks.bnr
            );
        }
        accepted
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
    fn quiet_pair_does_not_change_regular_score_rules() {
        let s = Scores {
            omni: 0.817,
            bnr: 0.817,
        };
        assert!(s.paired(Some(0.81)));
        assert!(!s.paired(None));
        assert!(!Scores {
            omni: 0.817,
            bnr: 0.809
        }
        .paired(Some(0.81)));
        assert!(!Scores {
            omni: 0.817,
            bnr: 0.91
        }
        .paired(Some(0.81)));
        for (dual, music, speech) in [
            (true, false, false),
            (true, true, false),
            (true, false, true),
            (false, false, false),
        ] {
            assert!(!s.accepts(0.98, dual, music, speech, ORION));
        }
    }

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

#[cfg(test)]
mod verification_tests {
    use super::*;
    use sha2::{Digest, Sha256};
    use std::fs;

    const PUBLIC: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/../../deploy/wakeword/default");

    // Exercise actual manifest loading with the public model and a one-unit
    // test verifier. No personal model or audio is needed in the checkout.
    fn detector(logit: Option<f32>) -> Detector {
        detector_with_overlap(logit, None)
    }

    fn detector_with_overlap(logit: Option<f32>, overlap: Option<f32>) -> Detector {
        let mut d = load_detector(logit.map(|value| network(value, overlap)));
        assert_eq!(d.has_verifier(), logit.is_some());
        assert_eq!(d.has_overlap_verifier(), overlap.is_some());
        d.set_quiet_paired_cutoff(Some(0.81));
        d
    }

    fn network(value: f32, overlap: Option<f32>) -> serde_json::Value {
        let bytes = fs::read(Path::new(PUBLIC).join("moysha.tflite")).unwrap();
        let hash: [u8; 32] = Sha256::digest(bytes).into();
        let mut net = serde_json::json!({
            "version": 1, "model_sha256": hash, "weights": vec![0.;640],
            "bias": [0.], "output": [0.], "offset": value
        });
        if let Some(value) = overlap {
            net["overlap"] = serde_json::json!({
                "weights": vec![0.;640], "bias": [0.], "output": [0.], "offset": value
            });
        }
        net
    }

    fn load_detector(net: Option<serde_json::Value>) -> Detector {
        let dir = tempfile::tempdir().unwrap();
        for name in ["moysha.json", "moysha.tflite"] {
            fs::copy(Path::new(PUBLIC).join(name), dir.path().join(name)).unwrap();
        }
        let path = dir.path().join("moysha.json");
        if let Some(net) = net {
            fs::write(path.with_extension("verify.json"), net.to_string()).unwrap();
        }
        let mut d = Detector::load(&path, true, None, 2000).unwrap();
        d.set_background_margin_db(4.);
        d.set_paired_cutoff(Some(0.93));
        d.set_playback_cutoff(Some(0.95));
        d
    }

    fn prime(d: &mut Detector) {
        let v = d.verifier.as_mut().unwrap();
        for i in 0..80 {
            let mut frame = [0.; 40];
            frame[0] = i as f32;
            v.push(&frame);
        }
    }

    fn pair(p: f32) -> Scores {
        Scores { omni: p, bnr: p }
    }

    #[test]
    fn public_model_quiet_wake_without_verifier() {
        // Five 120 ms tone pairs give the public model a marginal score.
        // Exercise the real frontend and both streams without a speech fixture.
        let mut pcm = vec![0; 96 * 512];
        for (a, b) in [
            (250, 1125),
            (500, 1000),
            (250, 2250),
            (3000, 3500),
            (750, 1375),
        ] {
            pcm.extend((0..1920).map(|i| {
                let tone = |hz: i32| (std::f64::consts::TAU * f64::from(i * hz) / 16000.).sin();
                (120. * (tone(a) + tone(b))).round() as i16
            }));
        }
        pcm.resize(144 * 512, 0);

        let replay = |d: &mut Detector, playback, speaking| {
            d.reset().unwrap();
            let mut peak = Scores::default();
            let mut hits = 0;
            for block in pcm.chunks(512) {
                let (scores, hit) = d.feed(block, block, playback, speaking).unwrap();
                peak.merge(scores);
                hits += usize::from(hit.is_some());
            }
            assert!(
                peak.paired(Some(0.81)) && !peak.paired(Some(0.93)),
                "{peak:?}"
            );
            hits
        };
        let mut d = load_detector(None);
        assert!(!d.has_verifier());
        assert_eq!(replay(&mut d, false, false), 0);
        d.set_quiet_paired_cutoff(Some(0.81));
        assert_eq!(replay(&mut d, false, false), 1);
        assert_eq!(replay(&mut d, true, false), 0);
        assert_eq!(replay(&mut d, true, true), 0);
        d.set_background_margin_db(0.);
        assert_eq!(replay(&mut d, false, false), 0);
    }

    #[test]
    fn incompatible_verifier_falls_back_to_unverified_detection() {
        let mut wrong_model = network(-10., Some(13.));
        wrong_model["model_sha256"] = serde_json::json!(vec![0u8; 32]);
        let mut broken_overlap = network(-10., Some(13.));
        broken_overlap["overlap"]["weights"] = serde_json::json!([]);
        for net in [wrong_model, broken_overlap] {
            let mut d = load_detector(Some(net));
            assert!(!d.has_verifier() && !d.has_overlap_verifier());
            assert!(d.room_accepts(&[], pair(0.95), true));
            d.set_quiet_paired_cutoff(Some(0.81));
            d.background.feed(&vec![0; 64 * 512]);
            assert!(d.room_accepts(&vec![40; 32 * 512], pair(0.85), false));
        }
    }

    #[test]
    fn word_logit_minimum_depends_on_the_candidate() {
        for (score, regular, minimum) in [(0.85, false, -1.), (0.95, true, 0.), (0.99, true, -3.)] {
            for logit in [minimum - 0.01, minimum] {
                let mut d = detector(Some(logit));
                prime(&mut d);
                d.background.feed(&vec![0; 64 * 512]);
                let hit = d.room_accepts(&vec![40; 32 * 512], pair(score), regular);
                assert_eq!(hit, logit == minimum, "score={score}, logit={logit}");
                assert_eq!(d.verification(), Some(logit));
            }
        }
    }

    #[test]
    fn extra_pair_needs_both_quiet_history_and_word_confirmation() {
        for (logit, expected) in [(None, false), (Some(2.99), false), (Some(3.), true)] {
            let mut d = detector(logit);
            if logit.is_some() {
                prime(&mut d);
            }
            assert!(!d.room_accepts(&[], pair(0.7), false));
            d.background.feed(&vec![2; 64 * 512]);
            d.background.feed(&vec![40; 32 * 512]);
            assert_eq!(d.room_accepts(&[], pair(0.7), false), expected);
            assert!(d.room_accepts(&[], pair(0.817), false));
            d.set_quiet_paired_cutoff(None);
            assert!(!d.room_accepts(&[], pair(0.7), false));
        }
    }

    #[test]
    fn weak_mixture_needs_a_full_window_and_its_own_strong_confirmation() {
        for (value, mid, weak) in [
            (None, false, false),
            (Some(9.99), false, false),
            (Some(10.), true, false),
            (Some(12.), true, true),
        ] {
            let mut d = detector_with_overlap(Some(20.), value);
            assert!(!d.overlap_accepts(pair(0.161)));
            prime(&mut d);
            assert_eq!(d.overlap_accepts(pair(0.161)), mid);
            assert_eq!(d.overlap_accepts(pair(0.08)), weak);
            assert!(!d.overlap_accepts(pair(0.05)));
            assert!(!d.overlap_accepts(Scores {
                omni: 0.4,
                bnr: 0.2
            }));
            d.set_quiet_paired_cutoff(None);
            assert!(!d.overlap_accepts(pair(0.161)));
            d.set_quiet_paired_cutoff(Some(0.81));
            d.set_background_margin_db(0.);
            assert!(!d.overlap_accepts(pair(0.161)));
        }
    }

    #[test]
    fn mixture_only_applies_in_room_mode_and_obeys_holdoff() {
        for (playback, speaking) in [(true, false), (true, true), (false, true), (false, false)] {
            let mut d = detector_with_overlap(Some(-10.), Some(13.));
            d.dual = true;
            d.evidence.push(512, pair(0.16), playback, speaking);
            prime(&mut d);
            let x = [0; 512];
            let hit = d.feed(&x, &x, playback, speaking).unwrap().1.is_some();
            assert_eq!(hit, !playback && !speaking);
            assert_eq!(d.overlap_logit().is_some(), hit);
            d.evidence.push(512, pair(0.16), playback, speaking);
            assert!(d.feed(&x, &x, playback, speaking).unwrap().1.is_none());
            assert_eq!(d.overlap_logit(), None);
        }
    }

    #[test]
    fn quieter_than_video_needs_a_matched_pair_and_high_word_logit() {
        for (logit, expected) in [(None, false), (Some(5.99), false), (Some(6.), true)] {
            let mut d = detector(logit);
            // 1.3 dB below the preceding video. The classifier is not
            // ready when the first peak arrives, then confirms the word.
            d.background.feed(&vec![43; 64 * 512]);
            d.background.feed(&vec![37; 32 * 512]);
            assert!(!d.room_accepts(&[], pair(0.948), true));
            assert!(d.background_rejected());
            if logit.is_some() {
                prime(&mut d);
            }
            assert!(!d.room_accepts(
                &[],
                Scores {
                    omni: 0.995,
                    bnr: 0.70
                },
                true
            ));
            assert_eq!(d.room_accepts(&[], pair(0.995), true), expected);
            assert_eq!(d.background_rejected(), !expected);
        }
    }

    #[test]
    fn false_spike_does_not_consume_a_later_strong_word_or_bypass_background() {
        let mut d = detector(Some(-10.));
        prime(&mut d);
        let x = [0; 512];
        d.dual = true;
        d.evidence.push(512, pair(0.99), false, false);
        assert!(d.feed(&x, &x, false, false).unwrap().1.is_none());
        assert_eq!(d.verification(), Some(-10.));
        assert_eq!(d.evidence.ready, 0);
        d.evidence.push(512, pair(0.99), false, false);
        assert!(d.feed(&x, &x, false, false).unwrap().1.is_some());
        assert!(d.evidence.ready > d.evidence.samples);
        d.reset().unwrap();
        assert_eq!(d.verifier.as_ref().unwrap().score(), None);
        d.background.feed(&vec![30; 96 * 512]);
        d.evidence.push(512, pair(0.99), false, false);
        d.evidence.push(512, pair(0.99), false, false);
        assert!(!d.room_accepts(&[], pair(0.99), true));
        assert!(d.background_rejected());
    }

    #[test]
    fn verified_music_needs_two_planes_and_cannot_use_room_or_tts_history() {
        let mut d = detector(Some(5.));
        d.dual = true;
        prime(&mut d);
        let x = [0; 512];
        let near = Scores {
            omni: 0.774,
            bnr: 0.912,
        };
        d.evidence.push(512, near, false, false);
        assert!(d.feed(&x, &x, true, false).unwrap().1.is_none());
        assert_eq!(d.verifier.as_ref().unwrap().score(), None);
        prime(&mut d);
        d.evidence
            .push(512, Scores { omni: 0.2, ..near }, true, false);
        assert!(d.feed(&x, &x, true, false).unwrap().1.is_none());
        d.evidence.push(512, near, true, false);
        assert!(d.feed(&x, &x, true, false).unwrap().1.is_some());
        d.reset().unwrap();
        prime(&mut d);
        d.evidence.push(512, near, true, true);
        assert!(d.feed(&x, &x, true, true).unwrap().1.is_none());
        assert_eq!(d.verifier.as_ref().unwrap().score(), None);
    }
}
