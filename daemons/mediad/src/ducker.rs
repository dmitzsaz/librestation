//! Smooth ramps of stream-level `softvol` controls. The user's `Master` is never touched.

use ls_hal::mixer::Mixer;
use std::collections::BTreeMap;
use std::time::{Duration, Instant};

struct Ramp {
    max: i64,
    current: f32,
    from: f32,
    to: f32,
    start: Instant,
    written: Option<i64>,
    /// After a failed write: next attempt and the current backoff (0.2 s … 5 s).
    retry_at: Option<Instant>,
    backoff: Duration,
}

const MIN_BACKOFF: Duration = Duration::from_millis(200);
const MAX_BACKOFF: Duration = Duration::from_secs(5);

pub struct Ducker {
    mixer: Box<dyn Mixer>,
    ramp: Duration,
    controls: BTreeMap<String, Ramp>,
}

impl Ducker {
    pub fn new(mixer: Box<dyn Mixer>, ramp: Duration) -> Self {
        Ducker {
            mixer,
            ramp,
            controls: BTreeMap::new(),
        }
    }

    pub fn register(&mut self, control: &str, max: i64) {
        let now = Instant::now();
        self.controls
            .entry(control.to_string())
            .or_insert_with(|| Ramp {
                max,
                current: max as f32,
                from: max as f32,
                to: max as f32,
                start: now,
                written: None,
                retry_at: None,
                backoff: MIN_BACKOFF,
            });
    }

    pub fn target(&mut self, control: &str, value: i64) {
        log::info!("duck {control} -> {value}");
        self.register(control, value.max(1));
        let r = self.controls.get_mut(control).unwrap();
        let value = value.clamp(0, r.max) as f32;
        if (r.to - value).abs() < 0.5 {
            return;
        }
        r.from = r.current;
        r.to = value;
        r.start = Instant::now();
    }

    pub fn busy(&self) -> bool {
        self.controls
            .values()
            .any(|r| r.written != Some(r.to.round() as i64))
    }

    pub fn tick(&mut self, now: Instant) {
        for (name, r) in self.controls.iter_mut() {
            let k = if self.ramp.is_zero() {
                1.0
            } else {
                (now.duration_since(r.start).as_secs_f32() / self.ramp.as_secs_f32()).min(1.0)
            };
            r.current = r.from + (r.to - r.from) * k;
            let v = r.current.round() as i64;
            if r.written != Some(v) && r.retry_at.is_none_or(|t| now >= t) {
                match self.mixer.set(name, v) {
                    Ok(()) => {
                        if r.retry_at.take().is_some() {
                            log::info!("duck {name}: recovered");
                        }
                        r.written = Some(v);
                        r.backoff = MIN_BACKOFF;
                    }
                    Err(e) => {
                        // Not written: keep it pending (stays `busy`) and retry with backoff, so
                        // a transient failure cannot leave the music ducked for good.
                        if r.retry_at.is_none() {
                            log::error!("duck {name}: {e} (retrying)");
                        }
                        r.retry_at = Some(now + r.backoff);
                        r.backoff = (r.backoff * 2).min(MAX_BACKOFF);
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ls_hal::mixer::SimMixer;

    #[test]
    fn ramps_down_and_up() {
        let m = SimMixer::default();
        let mut d = Ducker::new(Box::new(m.clone()), Duration::from_millis(100));
        d.register("c", 255);
        d.tick(Instant::now());
        d.target("c", 51);
        let t0 = Instant::now();
        d.tick(t0 + Duration::from_millis(50));
        let mid = m.values.lock().unwrap()["c"];
        assert!(mid > 51 && mid < 255, "{mid}");
        d.tick(t0 + Duration::from_millis(200));
        assert_eq!(m.values.lock().unwrap()["c"], 51);
        assert!(!d.busy());
    }

    #[test]
    fn failed_restore_is_retried() {
        let m = SimMixer::default();
        let mut d = Ducker::new(Box::new(m.clone()), Duration::ZERO);
        let t = Instant::now();
        d.register("c", 255);
        d.target("c", 51);
        d.tick(t);
        m.fail.store(true, std::sync::atomic::Ordering::SeqCst);
        d.target("c", 255);
        d.tick(t);
        assert!(d.busy());
        m.fail.store(false, std::sync::atomic::Ordering::SeqCst);
        d.tick(t + Duration::from_millis(100)); // still backing off
        assert_eq!(m.values.lock().unwrap()["c"], 51);
        d.tick(t + Duration::from_millis(250));
        assert_eq!(m.values.lock().unwrap()["c"], 255);
        assert!(!d.busy());
    }
}
