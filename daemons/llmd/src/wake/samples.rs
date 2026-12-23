//! Dev builds only. Both inputs are the exact 16 kHz planes fed to the model.
//! Audio stays in RAM until a detector event. No post-trigger audio is needed.
mod store;

use ls_wake::dual::Scores;
use serde_json::{json, Value};
use std::collections::VecDeque;
use std::sync::{
    atomic::{AtomicBool, AtomicU64, Ordering},
    mpsc::{self, SyncSender},
    Arc, Mutex,
};
use std::time::{SystemTime, UNIX_EPOCH};

const RATE: usize = 16_000;
const CLIP: usize = RATE * 3 / 2;
const RETRY_WINDOW: usize = RATE * 8;
const PEAK_GAP: usize = RATE * 3 / 4;
const BORDERLINE: f32 = 0.80;
const RETRY: f32 = 0.50;

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}

#[derive(Default, Clone)]
pub struct Monitor {
    pub busy: Arc<AtomicBool>,
    enabled: Arc<AtomicBool>,
    dropped: Arc<AtomicU64>,
    stats: Arc<Mutex<store::Stats>>,
}

impl Monitor {
    pub fn status(&self) -> Value {
        json!({
            "enabled": self.enabled.load(Ordering::Acquire),
            "conversation": self.busy.load(Ordering::Acquire),
            "queue_dropped": self.dropped.load(Ordering::Relaxed),
            "storage": *self.stats.lock().unwrap(),
            "borderline_min": BORDERLINE,
            "retry_min": RETRY,
            "retry_window_ms": RETRY_WINDOW * 1000 / RATE,
            "clip_ms": CLIP * 1000 / RATE,
        })
    }
}

#[derive(Clone, Copy)]
pub(super) struct Decision {
    pub score: Scores,
    pub playback: bool,
    pub accepted: bool,
    pub background: bool,
}

impl Decision {
    fn rank(self) -> (f32, f32) {
        (
            self.score.omni.max(self.score.bnr),
            self.score.omni.min(self.score.bnr),
        )
    }
}

struct Clip {
    decision: Decision,
    end: usize,
    ms: u64,
    omni: Vec<i16>,
    bnr: Vec<i16>,
}

// One isolated candidate, one hit, or up to two candidates followed by a hit.
type Group = Vec<Clip>;

pub(super) struct Recorder {
    monitor: Monitor,
    tx: SyncSender<Group>,
    history: VecDeque<(i16, i16)>,
    samples: usize,
    last_above: usize,
    peak: Option<Clip>,
    previous: VecDeque<Clip>,
}

impl Recorder {
    pub fn start(monitor: Monitor, word: &str) -> Option<Self> {
        let (tx, rx) = mpsc::sync_channel(8);
        store::start(monitor.clone(), word, rx).then(|| Self::new(monitor, tx))
    }

    fn new(monitor: Monitor, tx: SyncSender<Group>) -> Self {
        Self {
            monitor,
            tx,
            history: VecDeque::with_capacity(CLIP),
            samples: 0,
            last_above: 0,
            peak: None,
            previous: VecDeque::new(),
        }
    }

    pub fn reset(&mut self) {
        self.history.clear();
        self.samples = 0;
        self.last_above = 0;
        self.peak = None;
        self.previous.clear();
    }

    pub fn feed(&mut self, omni: &[i16], bnr: &[i16], excluded: bool, decision: Decision) {
        if excluded
            || self.monitor.busy.load(Ordering::Acquire)
            || !self.monitor.enabled.load(Ordering::Acquire)
            || omni.len() != bnr.len()
        {
            self.reset();
            return;
        }
        let excess = (self.history.len() + omni.len()).saturating_sub(CLIP);
        self.history.drain(..excess.min(self.history.len()));
        self.history
            .extend(omni.iter().copied().zip(bnr.iter().copied()));
        self.samples += omni.len();

        // A rolling score can persist across many frames. Count separate
        // attempts only after a dip and at least 750 ms between peaks.
        if self.samples - self.last_above >= RATE / 5
            && self
                .peak
                .as_ref()
                .is_some_and(|p| self.samples - p.end >= PEAK_GAP)
        {
            self.previous.push_back(self.peak.take().unwrap());
        }
        while self.previous.len() > 2
            || self
                .previous
                .front()
                .is_some_and(|p| self.samples - p.end > RETRY_WINDOW)
        {
            let p = self.previous.pop_front().unwrap();
            if p.decision.rank().0 >= BORDERLINE {
                self.send(vec![p]);
            }
        }
        if decision.accepted {
            // Replace any provisional peak from this word with the real
            // decision. The preceding clips remain explicitly unlabelled.
            let mut group: Group = self.previous.drain(..).collect();
            group.push(self.snapshot(decision));
            self.send(group);
            self.reset();
        } else if decision.rank().0 >= RETRY {
            self.last_above = self.samples;
            if self
                .peak
                .as_ref()
                .is_none_or(|p| decision.rank() > p.decision.rank())
            {
                self.peak = Some(self.snapshot(decision));
            }
        }
    }

    fn snapshot(&self, decision: Decision) -> Clip {
        let (omni, bnr) = self.history.iter().copied().unzip();
        Clip {
            decision,
            end: self.samples,
            ms: now_ms(),
            omni,
            bnr,
        }
    }

    fn send(&self, group: Group) {
        if self.tx.try_send(group).is_err() {
            self.monitor.dropped.fetch_add(1, Ordering::Relaxed);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::mpsc::Receiver;

    fn start() -> (Recorder, Receiver<Group>) {
        let (tx, rx) = mpsc::sync_channel(4);
        let m = Monitor::default();
        m.enabled.store(true, Ordering::Release);
        (Recorder::new(m, tx), rx)
    }

    fn scores(value: f32, accepted: bool) -> Decision {
        Decision {
            score: Scores {
                omni: value,
                bnr: value,
            },
            playback: false,
            background: !accepted && value > 0.93,
            accepted,
        }
    }

    fn block(r: &mut Recorder, value: f32, accepted: bool, tag: i16) {
        r.feed(&[tag; 512], &[-tag; 512], false, scores(value, accepted));
    }

    fn quiet(r: &mut Recorder, frames: usize) {
        for _ in 0..frames {
            block(r, 0., false, 0);
        }
    }

    #[test]
    fn two_prior_peaks_and_a_hit_are_a_single_ordered_group() {
        let (mut r, rx) = start();
        quiet(&mut r, 55);
        block(&mut r, 0.57, false, 1);
        quiet(&mut r, 54);
        block(&mut r, 0.99, false, 2);
        quiet(&mut r, 54);
        block(&mut r, 0.87, false, 3);
        block(&mut r, 0.96, true, 4);
        let g = rx.try_recv().unwrap();
        assert_eq!(g.len(), 3);
        for (c, tag) in g.iter().zip([1, 2, 4]) {
            assert_eq!(c.omni.len(), CLIP);
            assert_eq!(c.omni.last(), Some(&tag));
            assert_eq!(c.bnr.last(), Some(&-tag));
            assert_eq!(c.decision.accepted, tag == 4);
        }
        assert!(g[1].decision.background);
        assert_eq!(g[2].end - g[0].end, 111 * 512);
        quiet(&mut r, 260);
        assert!(rx.try_recv().is_err());
    }

    #[test]
    fn one_sustained_peak_is_not_a_retry_and_weak_isolated_speech_expires() {
        let (mut r, rx) = start();
        for _ in 0..55 {
            block(&mut r, 0.92, false, 1);
        }
        block(&mut r, 0.99, true, 2);
        assert_eq!(rx.try_recv().unwrap().len(), 1);
        block(&mut r, 0.7, false, 3);
        quiet(&mut r, 60);
        block(&mut r, 0.81, false, 4);
        block(&mut r, 0.91, false, 5);
        quiet(&mut r, 260);
        let g = rx.try_recv().unwrap();
        assert_eq!(g.len(), 1);
        assert_eq!(g[0].omni.last(), Some(&5));
        assert!(!g[0].decision.accepted);
        assert!(rx.try_recv().is_err());
    }

    #[test]
    fn mute_gap_dialogue_and_legacy_mono_break_history() {
        let (mut r, rx) = start();
        for why in 0..5 {
            block(&mut r, 0.90, false, 1);
            quiet(&mut r, 40);
            match why {
                0 => r.reset(),
                1 => r.feed(&[2; 512], &[], false, scores(1., true)),
                2 => r.feed(&[2; 512], &[3; 512], true, scores(1., true)),
                3 => {
                    r.monitor.busy.store(true, Ordering::Release);
                    block(&mut r, 1., true, 2);
                    r.monitor.busy.store(false, Ordering::Release);
                }
                _ => {
                    r.monitor.enabled.store(false, Ordering::Release);
                    block(&mut r, 1., true, 2);
                    r.monitor.enabled.store(true, Ordering::Release);
                }
            }
            block(&mut r, 0.99, true, 3);
            let g = rx.try_recv().unwrap();
            assert_eq!(g.len(), 1);
            assert_eq!(g[0].omni, [3; 512]);
            assert!(rx.try_recv().is_err());
        }
    }

    #[test]
    fn blocked_writer_drops_a_group_without_blocking_detection() {
        let (mut r, _rx) = start();
        for _ in 0..5 {
            block(&mut r, 1., true, 1);
        }
        assert_eq!(r.monitor.status()["queue_dropped"], 1);
    }
}
