//! Global volume: percent ↔ `Master Playback Volume` (handled by `hardvold`).

use ls_hal::mixer::{Mixer, MASTER};
use serde::Serialize;

pub struct Volume {
    mixer: Box<dyn Mixer>,
    curve: Vec<(u8, i64)>,
    max_level: u8,
    level: u8,
    muted: bool,
    /// Level restored on unmute.
    before_mute: u8,
    /// `Master` as last written or seen (an external value need not lie on our curve).
    /// None until it is known: every request must write then.
    raw: Option<i64>,
}

#[derive(Debug, Clone, Copy, Serialize, PartialEq, Eq)]
pub struct VolumeState {
    pub level: u8,
    pub muted: bool,
    pub raw: i64,
}

/// Piecewise-linear map, both directions.
pub fn to_raw(curve: &[(u8, i64)], pct: u8) -> i64 {
    let pct = pct.min(100);
    for w in curve.windows(2) {
        let ((p0, r0), (p1, r1)) = (w[0], w[1]);
        if pct >= p0 && pct <= p1 {
            if p1 == p0 {
                return r1;
            }
            return r0 + ((r1 - r0) * (pct - p0) as i64 + (p1 - p0) as i64 / 2) / (p1 - p0) as i64;
        }
    }
    curve.last().map(|c| c.1).unwrap_or(0)
}

pub fn from_raw(curve: &[(u8, i64)], raw: i64) -> u8 {
    // Closest percent whose raw value is nearest.
    (0..=100u8)
        .min_by_key(|&p| (to_raw(curve, p) - raw).abs())
        .unwrap_or(0)
}

impl Volume {
    pub fn new(mut mixer: Box<dyn Mixer>, curve: Vec<(u8, i64)>, max_level: u8) -> Self {
        let raw = mixer.get(MASTER).ok().and_then(|v| v.first().copied());
        let level = from_raw(&curve, raw.unwrap_or(0));
        match raw {
            Some(raw) => log::info!("volume: Master raw {raw} -> {level}%"),
            None => log::error!("volume: Master cannot be read"),
        }
        Volume {
            mixer,
            curve,
            max_level,
            level,
            muted: raw.unwrap_or(0) == 0,
            before_mute: level.max(10),
            raw,
        }
    }

    pub fn state(&self) -> VolumeState {
        VolumeState {
            level: self.level,
            muted: self.muted,
            raw: self.raw.unwrap_or(0),
        }
    }

    /// Writes the state `(level, muted, before_mute)` to `Master` and adopts it only if the
    /// write succeeded, so a failed write leaves the state matching the hardware.
    fn apply(&mut self, level: u8, muted: bool, before_mute: u8) -> Result<(), String> {
        let raw = if muted { 0 } else { to_raw(&self.curve, level) };
        self.mixer.set(MASTER, raw).map_err(|e| e.to_string())?;
        (self.level, self.muted, self.before_mute, self.raw) =
            (level, muted, before_mute, Some(raw));
        Ok(())
    }

    /// Returns `true` if anything changed.
    pub fn set(&mut self, level: u8) -> Result<bool, String> {
        let level = level.min(self.max_level);
        let changed = level != self.level || self.muted || self.raw.is_none();
        if changed {
            self.apply(level, false, self.before_mute)?;
        }
        Ok(changed)
    }

    /// Level and mute in one write (startup restore, apps): muting keeps `level` as the level
    /// restored on unmute, and never passes through an audible value.
    pub fn set_state(&mut self, level: u8, muted: bool) -> Result<bool, String> {
        let level = level.min(self.max_level);
        if !muted {
            return self.set(level);
        }
        // Exactly the requested (clamped) level is remembered for unmute — never the level the
        // hardware happened to have before (hardvold starts at 100%).
        if self.raw.is_some() && self.muted && self.level == level && self.before_mute == level {
            return Ok(false);
        }
        self.apply(level, true, level)?;
        Ok(true)
    }

    pub fn step(&mut self, delta: i32) -> Result<bool, String> {
        let base = if self.muted { 0 } else { self.level as i32 };
        self.set(base.saturating_add(delta).clamp(0, 100) as u8)
    }

    /// Re-reads `Master` after an ALSA change event. If someone else changed it (the value is
    /// not what we last wrote), takes it over as the current level and returns `true`.
    /// An unknown `Master` is not taken over: it is still at the 100% of `hardvold`, and the
    /// startup level is being retried.
    pub fn adopt_external(&mut self) -> Result<bool, String> {
        let Some(known) = self.raw else {
            return Ok(false);
        };
        let raw = self
            .mixer
            .get(MASTER)
            .map_err(|e| e.to_string())?
            .first()
            .copied()
            .unwrap_or(0);
        if raw == known {
            return Ok(false); // our own write
        }
        self.raw = Some(raw);
        if raw == 0 {
            if !self.muted {
                self.before_mute = self.level;
            }
            self.muted = true;
        } else {
            self.muted = false;
            self.level = from_raw(&self.curve, raw);
        }
        log::info!(
            "volume: Master changed externally to raw {raw} -> {}%{}",
            self.level,
            if self.muted { " (muted)" } else { "" }
        );
        Ok(true)
    }

    pub fn set_muted(&mut self, muted: bool) -> Result<bool, String> {
        if muted == self.muted && self.raw.is_some() {
            return Ok(false);
        }
        let (mut level, mut before) = (self.level, self.before_mute);
        if muted {
            before = level;
        } else if level == 0 {
            level = before;
        }
        let level = level.min(self.max_level);
        self.apply(level, muted, before)?;
        Ok(true)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ls_hal::mixer::SimMixer;

    fn curve() -> Vec<(u8, i64)> {
        crate::config::VolumeCfg::default().curve
    }

    #[test]
    fn curve_maps_stock_points() {
        let c = curve();
        assert_eq!(to_raw(&c, 0), 0);
        assert_eq!(to_raw(&c, 10), 14);
        assert_eq!(to_raw(&c, 50), 163);
        assert_eq!(to_raw(&c, 100), 255);
        assert_eq!(from_raw(&c, 14), 10);
        assert_eq!(from_raw(&c, 255), 100);
    }

    #[test]
    fn huge_steps_stop_at_the_ends() {
        let mut v = Volume::new(Box::new(SimMixer::with(MASTER, 14)), curve(), 100);
        v.step(i32::MAX).unwrap();
        assert_eq!(v.state().level, 100);
        v.step(i32::MIN).unwrap();
        assert_eq!(v.state().level, 0);
    }

    #[test]
    fn set_step_mute() {
        let m = SimMixer::with(MASTER, 14);
        let mut v = Volume::new(Box::new(m.clone()), curve(), 100);
        assert_eq!(v.state().level, 10);
        assert!(v.step(5).unwrap());
        assert_eq!(m.values.lock().unwrap()[MASTER], to_raw(&curve(), 15));
        assert!(v.set_muted(true).unwrap());
        assert_eq!(m.values.lock().unwrap()[MASTER], 0);
        assert!(v.set_muted(false).unwrap());
        assert_eq!(v.state().level, 15);
        assert!(!v.set(15).unwrap());
        // Someone else writes Master.
        assert!(!v.adopt_external().unwrap()); // our own value
        m.values.lock().unwrap().insert(MASTER.into(), 163);
        assert!(v.adopt_external().unwrap());
        assert_eq!(v.state().level, 50);
    }

    #[test]
    fn muted_state_in_one_write() {
        let m = SimMixer::with(MASTER, 14);
        let mut v = Volume::new(Box::new(m.clone()), curve(), 100);
        assert!(v.set_state(50, true).unwrap());
        assert_eq!(*m.log.lock().unwrap(), vec![(MASTER.to_string(), 0)]); // never 163
        assert!(v.state().muted);
        assert!(v.set_muted(false).unwrap());
        assert_eq!(v.state().level, 50);
    }

    #[test]
    fn muted_zero_restore_never_unmutes_loud() {
        let m = SimMixer::with(MASTER, 255); // hardvold
        let mut v = Volume::new(Box::new(m.clone()), curve(), 100);
        assert!(v.set_state(0, true).unwrap());
        assert!(v.set_muted(false).unwrap());
        assert_eq!(
            v.state(),
            VolumeState {
                level: 0,
                muted: false,
                raw: 0
            }
        );
        assert_eq!(
            *m.log.lock().unwrap(),
            vec![(MASTER.to_string(), 0), (MASTER.to_string(), 0)]
        );
    }

    struct Unreadable(SimMixer);
    impl Mixer for Unreadable {
        fn get(&mut self, _: &str) -> std::io::Result<Vec<i64>> {
            Err(std::io::Error::other("no such control"))
        }
        fn set(&mut self, control: &str, value: i64) -> std::io::Result<()> {
            self.0.set(control, value)
        }
    }

    #[test]
    fn an_unreadable_master_is_never_taken_for_silence() {
        let m = SimMixer::with(MASTER, 255); // hardvold
        let unknown = || Volume::new(Box::new(Unreadable(m.clone())), curve(), 100);
        for write in [
            |v: &mut Volume| v.set_muted(true),
            |v: &mut Volume| v.set_state(0, true),
            |v: &mut Volume| v.set(0),
        ] {
            m.values.lock().unwrap().insert(MASTER.into(), 255);
            let mut v = unknown();
            assert!(!v.adopt_external().unwrap());
            assert!(write(&mut v).unwrap());
            assert_eq!(m.values.lock().unwrap()[MASTER], 0);
            assert!(!write(&mut v).unwrap()); // now it is known
        }
    }

    #[test]
    fn failed_write_keeps_state() {
        let m = SimMixer::with(MASTER, 14);
        let mut v = Volume::new(Box::new(m.clone()), curve(), 100);
        m.fail.store(true, std::sync::atomic::Ordering::SeqCst);
        assert!(v.set(30).is_err());
        assert_eq!(
            v.state(),
            VolumeState {
                level: 10,
                muted: false,
                raw: 14
            }
        );
        assert!(v.set_muted(true).is_err());
        assert!(!v.state().muted);
        m.fail.store(false, std::sync::atomic::Ordering::SeqCst);
        assert!(v.set(30).unwrap()); // retried, not reported as unchanged
        assert_eq!(m.values.lock().unwrap()[MASTER], to_raw(&curve(), 30));
    }
}
