//! Countdown timers. Deadlines are wall-clock (Unix ms) so they survive a restart of `maind`
//! (`timer.state_file`). The nearest timer replaces the clock. When one runs out it rings
//! (screen clip + ring) until dismissed by a button, `timer.dismiss`, or `timer.ring_seconds`.

use ls_hal::frame::{ScreenFrame, SCREEN_H, SCREEN_W};
use ls_hal::gfx;
use serde::{Deserialize, Serialize};
use std::time::{Duration, Instant};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Timer {
    pub id: u64,
    pub label: Option<String>,
    pub duration_ms: u64,
    /// Unix ms.
    pub deadline_ms: u64,
    #[serde(skip)]
    since: Option<Instant>,
}

#[derive(Clone, Default, Serialize, Deserialize)]
pub struct Timers {
    pub list: Vec<Timer>,
    next_id: u64,
    #[serde(default)]
    pub ringing: Vec<Timer>,
}

pub fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

/// Only an explicitly empty object is the legacy cancel-all command.
pub fn cancel_id(p: &serde_json::Value) -> Result<Option<u64>, ls_ipc::RpcError> {
    let bad =
        || ls_ipc::RpcError::bad_params("expected {id: positive integer} or {} for all timers");
    let obj = p.as_object().ok_or_else(bad)?;
    if obj.is_empty() {
        return Ok(None);
    }
    if obj.len() != 1 {
        return Err(bad());
    }
    p["id"]
        .as_u64()
        .filter(|i| *i > 0)
        .map(Some)
        .ok_or_else(bad)
}

impl Timers {
    /// Missing file = no timers; a malformed one is reported (and set aside as `.bad`).
    pub fn load(path: Option<&str>) -> Timers {
        let Some(p) = path else {
            return Timers::default();
        };
        let text = match std::fs::read_to_string(p) {
            Ok(t) => t,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Timers::default(),
            Err(e) => {
                log::error!("timer state {p}: {e}");
                return Timers::default();
            }
        };
        let mut timers: Self = serde_json::from_str(&text).unwrap_or_else(|e| {
            log::error!(
                "timer state {p} is malformed ({e}); kept as {p}.bad, starting without timers"
            );
            let _ = std::fs::rename(p, format!("{p}.bad"));
            Timers::default()
        });
        timers.list.sort_by_key(|t| t.deadline_ms);
        timers
    }

    pub fn save(&self, path: Option<&str>) -> std::io::Result<()> {
        match path {
            Some(p) => ls_ipc::write_atomic(p, serde_json::to_string(self).unwrap().as_bytes()),
            None => Ok(()),
        }
    }

    pub fn start(&mut self, now: u64, duration_ms: u64, label: Option<String>) -> Timer {
        self.next_id += 1;
        let t = Timer {
            id: self.next_id,
            label,
            duration_ms,
            deadline_ms: now + duration_ms,
            since: None,
        };
        self.list.push(t.clone());
        self.list.sort_by_key(|t| t.deadline_ms);
        t
    }

    /// `None` cancels all; returns the cancelled timers.
    pub fn cancel(&mut self, id: Option<u64>) -> Vec<Timer> {
        let mut gone = Vec::new();
        self.list.retain(|t| {
            if id.is_none_or(|i| t.id == i) {
                gone.push(t.clone());
                false
            } else {
                true
            }
        });
        gone
    }

    /// Removes and returns the timers that have run out.
    pub fn due(&mut self, now: u64) -> Vec<Timer> {
        let n = self.list.partition_point(|t| t.deadline_ms <= now);
        self.list.drain(..n).collect()
    }

    /// Restore a signal from its wall deadline once. Clock changes after that
    /// must not silence an active signal or extend its lifetime.
    pub fn tick(
        &mut self,
        wall: u64,
        now: Instant,
        ring_for: Duration,
    ) -> (Vec<Timer>, Vec<Timer>) {
        let due = self.due(wall);
        self.ringing.extend(due.iter().cloned());
        let mut expired = Vec::new();
        self.ringing.retain_mut(|timer| {
            if timer.since.is_none() {
                timer.since = wall
                    .checked_sub(timer.deadline_ms)
                    .and_then(|ms| now.checked_sub(Duration::from_millis(ms)));
            }
            if timer
                .since
                .is_some_and(|start| now.duration_since(start) < ring_for)
            {
                true
            } else {
                expired.push(timer.clone());
                false
            }
        });
        (due, expired)
    }

    pub fn ringing_since(&self) -> Option<Instant> {
        self.ringing.first()?.since
    }

    /// Keep the stock MM:SS digits when they fit. Longer timers show HH:MM,
    /// rounded up. The shrinking line distinguishes both formats from the clock.
    pub fn countdown(&self, now: u64) -> Option<ScreenFrame> {
        let t = self.list.first()?;
        let ms = t.deadline_ms.saturating_sub(now).min(t.duration_ms);
        let mut frame = if ms.div_ceil(1000) < 100 * 60 {
            gfx::countdown(ms, 255)
        } else {
            let minutes = ms.div_ceil(60_000) as u32;
            gfx::digits_pair(minutes / 60, minutes % 60, true, 255)
        };
        let lit = ms
            .saturating_mul(SCREEN_W as u64)
            .div_ceil(t.duration_ms.max(1));
        for x in 0..lit {
            frame.set(x as i32, SCREEN_H as i32 - 1, 128);
        }
        Some(frame)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn start_due_cancel_countdown() {
        let mut t = Timers::default();
        let a = t.start(1_000, 300_000, Some("tea".into()));
        let b = t.start(1_000, 60_000, None);
        assert_eq!(t.list[0].id, b.id); // nearest first
        assert_eq!(t.countdown(1_000).unwrap().get(20, 11), 128);
        assert!(t.due(60_999).is_empty());
        assert_eq!(t.due(61_000), vec![b]);
        assert_eq!(t.cancel(Some(a.id)).len(), 1);
        assert!(t.list.is_empty());
        assert!(t.countdown(0).is_none());
        t.start(0, 7_200_000, None);
        let json = serde_json::to_string(&t).unwrap();
        let back: Timers = serde_json::from_str(&json).unwrap();
        assert_eq!(back.list.len(), 1);
        assert_eq!(t.cancel(None).len(), 1);
    }

    #[test]
    fn restored_ring_has_only_the_remaining_time_even_if_the_clock_changes() {
        let mut timers = Timers::default();
        timers.start(0, 1000, None);
        let ring = Duration::from_secs(10);
        let t = Instant::now();
        timers.tick(1000, t, ring);
        let mut restored: Timers =
            serde_json::from_value(serde_json::to_value(timers).unwrap()).unwrap();
        restored.tick(9000, t + Duration::from_secs(8), ring);
        assert!(restored
            .tick(0, t + Duration::from_secs(9), ring)
            .1
            .is_empty());
        assert_eq!(restored.tick(0, t + ring, ring).1.len(), 1);
    }

    #[test]
    fn malformed_parameters_never_cancel_all() {
        use serde_json::json;
        for p in [
            json!({"timer_id":1}),
            json!({"id":null}),
            json!(null),
            json!({"all":false}),
            json!({"id":0}),
        ] {
            assert!(cancel_id(&p).is_err());
        }
        assert_eq!(cancel_id(&json!({})).unwrap(), None);
        assert_eq!(cancel_id(&json!({"id":3})).unwrap(), Some(3));
    }

    #[test]
    fn nearest_timer_digits_and_progress_survive_restart() {
        let mut timers = Timers::default();
        timers.start(0, 86_400_000, None);
        timers.start(0, 480_000, Some("пельмени".into()));
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("timers.json");
        timers.save(path.to_str()).unwrap();
        let mut timers = Timers::load(path.to_str());
        let check = |timers: &Timers, now, left, right, bars| {
            let mut expected = gfx::digits_pair(left, right, true, 255);
            for x in 0..bars {
                expected.set(x, 11, 128);
            }
            assert_eq!(timers.countdown(now), Some(expected));
        };
        check(&timers, 0, 8, 0, 21);
        check(&timers, 240_001, 4, 0, 11);
        check(&timers, 479_999, 0, 1, 1);
        assert_eq!(timers.due(480_000).len(), 1);
        check(&timers, 480_000, 23, 52, 21);
        check(&timers, 86_400_000 - 5_999_001, 1, 40, 2);
        check(&timers, 86_400_000 - 5_999_000, 99, 59, 2);
    }
}
