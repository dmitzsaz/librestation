//! Countdown timers. Deadlines are wall-clock (Unix ms) so they survive a restart of `maind`
//! (`timer.state_file`). The nearest timer under 100 minutes replaces the clock with the stock
//! `MM:SS` countdown; when one runs out it rings (screen clip + ring) until dismissed by a
//! button, `timer.dismiss`, or `timer.ring_seconds`.

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Timer {
    pub id: u64,
    pub label: Option<String>,
    pub duration_ms: u64,
    /// Unix ms.
    pub deadline_ms: u64,
}

#[derive(Default, Serialize, Deserialize)]
pub struct Timers {
    pub list: Vec<Timer>,
    next_id: u64,
}

/// Countdown shown only below this (stock: `MM:SS`, rejects ≥ 100 min).
pub const COUNTDOWN_MAX_MS: u64 = 100 * 60 * 1000;

pub fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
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
        serde_json::from_str(&text).unwrap_or_else(|e| {
            log::error!(
                "timer state {p} is malformed ({e}); kept as {p}.bad, starting without timers"
            );
            let _ = std::fs::rename(p, format!("{p}.bad"));
            Timers::default()
        })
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
        };
        self.list.push(t.clone());
        self.list.sort_by_key(|t| t.deadline_ms);
        t
    }

    /// `None` cancels all; returns the cancelled timers.
    pub fn cancel(&mut self, id: Option<u64>) -> Vec<Timer> {
        let (gone, keep) = std::mem::take(&mut self.list)
            .into_iter()
            .partition(|t| id.is_none_or(|i| t.id == i));
        self.list = keep;
        gone
    }

    /// Removes and returns the timers that have run out.
    pub fn due(&mut self, now: u64) -> Vec<Timer> {
        let (gone, keep) = std::mem::take(&mut self.list)
            .into_iter()
            .partition(|t| t.deadline_ms <= now);
        self.list = keep;
        gone
    }

    /// Remaining time of the nearest timer if it is short enough for the countdown screen.
    pub fn countdown(&self, now: u64) -> Option<u64> {
        let r = self.list.first()?.deadline_ms.saturating_sub(now);
        (r < COUNTDOWN_MAX_MS).then_some(r)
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
        assert_eq!(t.countdown(1_000), Some(60_000));
        assert!(t.due(60_999).is_empty());
        assert_eq!(t.due(61_000), vec![b]);
        assert_eq!(t.cancel(Some(a.id)).len(), 1);
        assert!(t.list.is_empty());
        t.start(0, 2 * COUNTDOWN_MAX_MS, None);
        assert_eq!(t.countdown(0), None); // long timers keep the clock on screen
        let json = serde_json::to_string(&t).unwrap();
        let back: Timers = serde_json::from_str(&json).unwrap();
        assert_eq!(back.list.len(), 1);
        assert_eq!(t.cancel(None).len(), 1);
    }
}
