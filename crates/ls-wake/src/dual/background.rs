//! External speech reaches both Orion planes almost identically. Compare
//! the word against the room before it, using only 32 ms power estimates.
use std::collections::VecDeque;

const FRAME: usize = 512;
const WORD: usize = 32;
const HISTORY: usize = 2 * WORD;
const MIN_ACTIVE: usize = 16;
const MIN_SPAN: usize = 32;
const ACTIVE_POWER: f32 = 8.0 * 8.0; // -72 dBFS RMS on unamplified Omni

// A plosive or a click should not dominate either level.
fn p90(a: &mut [f32]) -> f32 {
    let index = a.len() * 9 / 10;
    (*a.select_nth_unstable_by(index, f32::total_cmp).1).max(1.)
}

#[derive(Default)]
pub(super) struct Background {
    power: VecDeque<f32>,
    partial: f32,
    samples: usize,
    pub(super) blocked: bool,
}

impl Background {
    pub fn clear(&mut self) {
        self.power.clear();
        self.partial = 0.;
        self.samples = 0;
        self.blocked = false;
    }

    pub fn feed(&mut self, mut pcm: &[i16]) {
        while !pcm.is_empty() {
            let n = (FRAME - self.samples).min(pcm.len());
            self.partial += pcm[..n].iter().map(|&x| (x as f32).powi(2)).sum::<f32>();
            self.samples += n;
            pcm = &pcm[n..];
            if self.samples == FRAME {
                if self.power.len() == HISTORY + WORD {
                    self.power.pop_front();
                }
                self.power.push_back(self.partial / FRAME as f32);
                self.partial = 0.;
                self.samples = 0;
            }
        }
    }

    /// Only relax the score threshold with a full, quiet baseline and a
    /// distinct word. Missing history on startup or after playback is unknown.
    pub(super) fn isolated_word(&self, margin_db: f32) -> bool {
        if self.power.len() != HISTORY + WORD || self.blocked {
            return false;
        }
        let mut frames = [0.; HISTORY + WORD];
        for (out, &p) in frames.iter_mut().zip(&self.power) {
            *out = p;
        }
        let (before, word) = frames.split_at_mut(HISTORY);
        let (base, peak) = (p90(before), p90(word));
        base < ACTIVE_POWER
            && peak >= ACTIVE_POWER
            && 10. * (peak / base).log10() >= margin_db.max(10.)
    }

    /// Leave quiet rooms and isolated sounds alone. Require at least half
    /// a second of activity spread across a second or more before the word.
    fn contrast_db(&self) -> Option<f32> {
        let n = self.power.len().checked_sub(WORD)?;
        let mut frames = [0.; HISTORY + WORD];
        for (out, &p) in frames.iter_mut().zip(&self.power) {
            *out = p;
        }
        let (before, word) = frames[..self.power.len()].split_at_mut(n);
        let active = |&p: &f32| p >= ACTIVE_POWER;
        if before.iter().copied().filter(active).count() < MIN_ACTIVE
            || before.iter().rposition(active)? - before.iter().position(active)? < MIN_SPAN
        {
            return None;
        }
        Some(10. * (p90(word) / p90(before)).log10())
    }

    /// Check once per candidate. Otherwise the same peak could pass later
    /// when the room history slides out, or an unrelated sound gets louder.
    pub fn allows(&mut self, score: f32, candidate: bool, margin_db: f32) -> bool {
        if score < 0.5 {
            self.blocked = false;
        }
        if !candidate || self.blocked {
            return false;
        }
        if let Some(db) = self.contrast_db().filter(|&db| db < margin_db) {
            self.blocked = true;
            log::info!("wake low contrast score={score:.3} rise_db={db:.1}");
            return false;
        }
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn frames(room: &mut Background, blocks: usize, level: i16) {
        for _ in 0..blocks {
            room.feed(&[level; FRAME]);
        }
    }

    #[test]
    fn isolated_word_needs_full_quiet_history_and_a_clear_rise() {
        let mut room = Background::default();
        frames(&mut room, HISTORY - 1, 3);
        frames(&mut room, WORD, 10);
        assert!(!room.isolated_word(4.));
        frames(&mut room, 1, 10);
        assert!(room.isolated_word(4.));
        assert!(!room.isolated_word(12.));
        room.clear();
        assert!(!room.isolated_word(4.));

        for (base, word) in [(2, 7), (5, 14), (8, 50), (30, 34)] {
            room.clear();
            frames(&mut room, HISTORY, base);
            frames(&mut room, WORD - 1, word);
            frames(&mut room, 1, 1000);
            assert!(!room.isolated_word(4.), "base={base} word={word}");
        }
    }

    #[test]
    fn video_at_a_steady_level_does_not_wake_even_at_a_high_score() {
        let mut room = Background::default();
        frames(&mut room, HISTORY, 30);
        frames(&mut room, WORD - 1, 34);
        frames(&mut room, 1, 1200); // isolated click
        assert!(!room.allows(0.957, true, 4.));
        // A later peak from the same word cannot retry with different acoustics.
        frames(&mut room, 6, 80);
        assert!(!room.allows(0.996, true, 4.));
        frames(&mut room, HISTORY, 2);
        frames(&mut room, WORD, 35);
        assert!(!room.isolated_word(4.));
        assert!(!room.allows(0.2, false, 4.));
        assert!(room.isolated_word(4.));
        assert!(room.allows(0.957, true, 4.));
    }

    #[test]
    fn quiet_and_one_earlier_word_keep_the_sensitive_threshold() {
        let mut room = Background::default();
        frames(&mut room, HISTORY, 2);
        frames(&mut room, WORD, 6);
        assert!(room.allows(0.942, true, 4.));
        frames(&mut room, 20, 45);
        frames(&mut room, 12, 1);
        frames(&mut room, WORD, 25);
        assert!(room.allows(0.942, true, 4.));
    }

    #[test]
    fn contrast_is_independent_of_chunk_size_and_reset_clears_veto() {
        let mut room = Background::default();
        let mut pcm = vec![40; HISTORY * FRAME];
        pcm.extend(vec![60; WORD * FRAME]);
        for chunk in pcm.chunks(333) {
            room.feed(chunk);
        }
        assert!((room.contrast_db().unwrap() - 3.522).abs() < 0.01);
        assert!(!room.allows(0.996, true, 4.));
        room.clear();
        assert_eq!(room.contrast_db(), None);
        assert!(room.allows(0.942, true, 4.));
    }
}
