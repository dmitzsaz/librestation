//! "Do not disturb": schedule + manual override.
//!
//! The effective state follows the schedule; a manual choice (button chord, API) overrides it
//! until the next schedule edge, so "turned it off at 23:30" stays off for the night and the
//! schedule takes over again the next evening.

use crate::config::DndWindow;

/// Minutes since local midnight.
pub fn parse_hhmm(s: &str) -> Option<u32> {
    let (h, m) = s.trim().split_once(':')?;
    let (h, m): (u32, u32) = (h.parse().ok()?, m.parse().ok()?);
    (h < 24 && m < 60).then_some(h * 60 + m)
}

pub struct Dnd {
    windows: Vec<(u32, u32)>,
    manual: Option<bool>,
    last_scheduled: Option<bool>,
    on: bool,
}

impl Dnd {
    pub fn new(schedule: &[DndWindow]) -> Self {
        let windows = schedule
            .iter()
            .filter_map(|w| match (parse_hhmm(&w.from), parse_hhmm(&w.to)) {
                (Some(a), Some(b)) if a != b => Some((a, b)),
                _ => {
                    log::warn!("dnd: bad window {w:?}");
                    None
                }
            })
            .collect();
        Dnd {
            windows,
            manual: None,
            last_scheduled: None,
            on: false,
        }
    }

    pub fn scheduled(&self, minute: u32) -> bool {
        self.windows.iter().any(|&(a, b)| {
            if a < b {
                minute >= a && minute < b
            } else {
                minute >= a || minute < b
            }
        })
    }

    /// Re-evaluates at local `minute`; returns `Some(new)` when the effective state changed.
    pub fn update(&mut self, minute: u32) -> Option<bool> {
        let s = self.scheduled(minute);
        if self.last_scheduled.is_some_and(|prev| prev != s) {
            self.manual = None; // schedule edge: the schedule takes over again
        }
        self.last_scheduled = Some(s);
        self.apply(self.manual.unwrap_or(s))
    }

    /// Manual on/off; `None` returns to the schedule.
    pub fn set(&mut self, minute: u32, on: Option<bool>) -> Option<bool> {
        self.manual = on;
        let s = self.scheduled(minute);
        self.last_scheduled = Some(s);
        self.apply(on.unwrap_or(s))
    }

    pub fn toggle(&mut self, minute: u32) -> Option<bool> {
        let next = !self.on;
        self.set(minute, Some(next))
    }

    fn apply(&mut self, on: bool) -> Option<bool> {
        (on != self.on).then(|| {
            self.on = on;
            on
        })
    }

    pub fn on(&self) -> bool {
        self.on
    }

    pub fn last_scheduled(&self) -> bool {
        self.last_scheduled.unwrap_or(false)
    }

    pub fn manual(&self) -> Option<bool> {
        self.manual
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn w(a: &str, b: &str) -> DndWindow {
        DndWindow {
            from: a.into(),
            to: b.into(),
        }
    }

    #[test]
    fn schedule_across_midnight_and_manual_override() {
        let mut d = Dnd::new(&[w("23:00", "08:00")]);
        let m = |h: u32, mm: u32| h * 60 + mm;
        assert_eq!(d.update(m(22, 0)), None);
        assert_eq!(d.update(m(23, 0)), Some(true));
        assert!(d.scheduled(m(3, 0)));
        // Turned off by hand at night: stays off until the morning edge…
        assert_eq!(d.toggle(m(23, 30)), Some(false));
        assert_eq!(d.update(m(2, 0)), None);
        assert_eq!(d.update(m(8, 0)), None); // edge to "off" clears the override, state stays off
        assert_eq!(d.manual(), None);
        // …and the schedule works again the next evening.
        assert_eq!(d.update(m(23, 0)), Some(true));
        // Turned on by hand during the day: holds until the evening edge.
        let mut d = Dnd::new(&[w("23:00", "08:00")]);
        d.update(m(12, 0));
        assert_eq!(d.set(m(12, 0), Some(true)), Some(true));
        assert_eq!(d.update(m(18, 0)), None);
        assert!(d.on());
        assert_eq!(d.set(m(18, 0), None), Some(false)); // back to the schedule
        assert_eq!(parse_hhmm("24:00"), None);
    }
}
