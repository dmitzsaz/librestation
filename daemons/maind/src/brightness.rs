//! Automatic brightness from the light sensor.

use crate::config::BrightnessCfg;

pub struct AutoBrightness {
    cfg: BrightnessCfg,
    smoothed: Option<f32>,
    applied: Option<u8>,
}

impl AutoBrightness {
    pub fn new(cfg: BrightnessCfg) -> Self {
        AutoBrightness {
            cfg,
            smoothed: None,
            applied: None,
        }
    }

    pub fn cfg(&self) -> &BrightnessCfg {
        &self.cfg
    }

    pub fn set_manual(&mut self, level: Option<u8>) {
        match level {
            Some(l) => {
                self.cfg.auto = false;
                self.cfg.manual_level = l;
            }
            None => self.cfg.auto = true,
        }
        self.applied = None;
    }

    /// Interpolates the curve on log10(lux + 1).
    pub fn curve_level(&self, lux: f32) -> u8 {
        let x = (lux.max(0.0) + 1.0).log10();
        let pts: Vec<(f32, f32)> = self
            .cfg
            .curve
            .iter()
            .map(|&(l, v)| ((l + 1.0).log10(), v as f32))
            .collect();
        let v = match pts.iter().position(|&(px, _)| px >= x) {
            None => pts.last().map(|p| p.1).unwrap_or(255.0),
            Some(0) => pts[0].1,
            Some(i) => {
                let ((x0, y0), (x1, y1)) = (pts[i - 1], pts[i]);
                y0 + (y1 - y0) * (x - x0) / (x1 - x0)
            }
        };
        (v.round() as u8).max(self.cfg.min_level)
    }

    /// Feeds one sensor sample taken `dt` seconds after the previous one; returns the new
    /// level when it should be applied (changed by more than the hysteresis).
    pub fn update(&mut self, lux: Option<f32>, dt: f32) -> Option<u8> {
        let target = if self.cfg.auto {
            let lux = lux?;
            let a = if self.cfg.smoothing_s <= 0.0 {
                1.0
            } else {
                (dt / self.cfg.smoothing_s).clamp(0.0, 1.0)
            };
            let s = match self.smoothed {
                None => lux,
                Some(prev) => prev + a * (lux - prev),
            };
            self.smoothed = Some(s);
            self.curve_level(s)
        } else {
            self.cfg.manual_level
        };
        let hysteresis = 3;
        match self.applied {
            Some(a)
                if (a as i32 - target as i32).abs() < hysteresis
                    && target != self.cfg.min_level
                    && target != 255 =>
            {
                None
            }
            Some(a) if a == target => None,
            _ => {
                self.applied = Some(target);
                Some(target)
            }
        }
    }

    /// The last level could not be written: apply it again on the next update.
    pub fn retry(&mut self) {
        self.applied = None;
    }

    pub fn level(&self) -> Option<u8> {
        self.applied
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dark_is_dim_bright_is_full() {
        let mut b = AutoBrightness::new(BrightnessCfg {
            smoothing_s: 0.0,
            ..Default::default()
        });
        assert_eq!(b.update(Some(0.0), 1.0), Some(6));
        assert_eq!(b.update(Some(5000.0), 1.0), Some(255));
        assert!(b.curve_level(50.0) > b.curve_level(5.0));
    }

    #[test]
    fn smoothing_and_hysteresis() {
        let mut b = AutoBrightness::new(BrightnessCfg {
            smoothing_s: 10.0,
            ..Default::default()
        });
        let first = b.update(Some(50.0), 0.5).unwrap();
        // A single bright spike moves the level only a little.
        let after = b.update(Some(1000.0), 0.5).unwrap_or(first);
        assert!(after < 200, "{after}");
        // Manual override wins.
        b.set_manual(Some(42));
        assert_eq!(b.update(None, 0.5), Some(42));
        assert_eq!(b.update(None, 0.5), None);
    }
}
