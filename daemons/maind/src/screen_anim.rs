//! System screen animations from the stock clips (`display.animations_dir`):
//!
//! * `volume.led` — one strip of 500 frames, 5 frames per percent; the number rolls from one
//!   ten to the next and settles on 0, 10 … 100. A change plays the strip from the level shown
//!   to the new one (faster for long jumps), then holds;
//! * `sound_mute.led` — single frame (crossed speaker), held;
//! * `mute.led` / `unmute.led` — microphone switch, played once (~1 s).
//!
//! Without the clips the caller falls back to the built-in `gfx` overlays.

use ls_hal::frame::ScreenFrame;
use ls_hal::ledclip::ScreenClip;
use std::path::Path;
use std::time::{Duration, Instant};

#[derive(Default)]
pub struct Clips {
    pub volume: Option<ScreenClip>,
    pub sound_mute: Option<ScreenClip>,
    pub mic_mute: Option<ScreenClip>,
    pub mic_unmute: Option<ScreenClip>,
    /// `timer/timer_bell.led`, looped while a timer rings.
    pub bell: Option<ScreenClip>,
}

impl Clips {
    pub fn load(dir: Option<&str>) -> Clips {
        let Some(dir) = dir else {
            return Clips::default();
        };
        let get = |name: &str| match ScreenClip::load(Path::new(dir).join(name)) {
            Ok(c) => {
                log::info!("screen clip {name}: {} frames", c.len());
                Some(c)
            }
            Err(e) => {
                log::warn!("screen clip {e}");
                None
            }
        };
        Clips {
            volume: get("volume.led"),
            sound_mute: get("sound_mute.led"),
            mic_mute: get("mute.led"),
            mic_unmute: get("unmute.led"),
            bell: get("timer/timer_bell.led"),
        }
    }
}

/// Frame of a looped clip `elapsed_ms` after its start.
pub fn looped(c: &ScreenClip, elapsed_ms: u64) -> &ScreenFrame {
    let mut t = elapsed_ms % c.duration_ms().max(1);
    for (f, &m) in c.frames.iter().zip(&c.ms) {
        if t < m as u64 {
            return f;
        }
        t -= m as u64;
    }
    c.frames.last().unwrap()
}

/// Frame of the volume strip where `level` (percent) is shown; levels between tens round to the
/// nearest ten, as the stock strip only settles on tens.
pub fn volume_frame(level: u8, frames: usize) -> usize {
    ((level.min(100) as usize + 5) / 10 * 50).min(frames.saturating_sub(1))
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Which {
    MicMute,
    MicUnmute,
}

enum State {
    Idle,
    Volume {
        pos: usize,
        target: usize,
        last: Instant,
        settled: Option<Instant>,
    },
    Clip {
        which: Which,
        start: Instant,
    },
    Still {
        frame: Box<ScreenFrame>,
        until: Instant,
    },
}

pub struct ScreenAnim {
    clips: Clips,
    hold: Duration,
    state: State,
}

impl ScreenAnim {
    pub fn new(clips: Clips, hold: Duration) -> Self {
        ScreenAnim {
            clips,
            hold,
            state: State::Idle,
        }
    }

    /// Returns `false` when the clip is missing (caller draws the fallback).
    pub fn volume(&mut self, now: Instant, from: u8, to: u8) -> bool {
        let Some(c) = &self.clips.volume else {
            return false;
        };
        let target = volume_frame(to, c.len());
        let pos = match self.state {
            // Keep rolling from where the strip is now.
            State::Volume { pos, .. } => pos,
            _ => volume_frame(from, c.len()),
        };
        self.state = State::Volume {
            pos,
            target,
            last: now,
            settled: (pos == target).then_some(now),
        };
        true
    }

    pub fn sound_muted(&mut self, now: Instant) -> bool {
        let Some(c) = &self.clips.sound_mute else {
            return false;
        };
        self.state = State::Still {
            frame: Box::new(c.frames[0].clone()),
            until: now + self.hold,
        };
        true
    }

    pub fn mic(&mut self, now: Instant, muted: bool) -> bool {
        let which = if muted {
            Which::MicMute
        } else {
            Which::MicUnmute
        };
        if self.clip(which).is_none() {
            return false;
        }
        self.state = State::Clip { which, start: now };
        true
    }

    fn clip(&self, w: Which) -> Option<&ScreenClip> {
        match w {
            Which::MicMute => self.clips.mic_mute.as_ref(),
            Which::MicUnmute => self.clips.mic_unmute.as_ref(),
        }
    }

    pub fn bell(&self) -> Option<&ScreenClip> {
        self.clips.bell.as_ref()
    }

    #[cfg(test)]
    pub fn active(&self) -> bool {
        !matches!(self.state, State::Idle)
    }

    /// Current frame, advancing by wall-clock time; `None` once finished.
    pub fn frame(&mut self, now: Instant) -> Option<ScreenFrame> {
        let hold = self.hold;
        let out = match &mut self.state {
            State::Idle => None,
            State::Volume {
                pos,
                target,
                last,
                settled,
            } => {
                let c = self.clips.volume.as_ref()?;
                let steps = (now.duration_since(*last).as_millis() / 20) as usize;
                if steps > 0 && *pos != *target {
                    *last = now;
                    let dist = pos.abs_diff(*target);
                    // Catch up fast while far behind (one ten in ~0.25 s, so the number keeps
                    // up with the touch ring), easing to the stock 50 fps near the target.
                    let adv = (steps * (1 + dist / 16)).min(dist);
                    *pos = if *target > *pos {
                        *pos + adv
                    } else {
                        *pos - adv
                    };
                    if *pos == *target {
                        *settled = Some(now);
                    }
                }
                match settled {
                    Some(t) if now.duration_since(*t) >= hold => None,
                    _ => Some(c.frames[*pos].clone()),
                }
            }
            State::Clip { which, start } => {
                let (w, s) = (*which, *start);
                let c = self.clip(w)?;
                let mut t = now.duration_since(s).as_millis() as u64;
                c.ms.iter()
                    .position(|&m| {
                        let hit = t < m as u64;
                        t = t.saturating_sub(m as u64);
                        hit
                    })
                    .map(|i| c.frames[i].clone())
            }
            State::Still { frame, until } => (now < *until).then(|| (**frame).clone()),
        };
        if out.is_none() {
            self.state = State::Idle;
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn strip(n: usize) -> ScreenClip {
        let frames = (0..n)
            .map(|i| {
                let mut f = ScreenFrame::default();
                f.px[0] = (i % 256) as u8;
                f.px[1] = (i / 256) as u8;
                f
            })
            .collect();
        ScreenClip {
            frames,
            ms: vec![20; n],
        }
    }
    fn idx(f: &ScreenFrame) -> usize {
        f.px[0] as usize + f.px[1] as usize * 256
    }

    #[test]
    fn frame_mapping() {
        assert_eq!(volume_frame(0, 500), 0);
        assert_eq!(volume_frame(10, 500), 50);
        assert_eq!(volume_frame(14, 500), 50);
        assert_eq!(volume_frame(15, 500), 100);
        assert_eq!(volume_frame(100, 500), 499);
    }

    #[test]
    fn volume_rolls_then_holds_then_ends() {
        let t = Instant::now();
        let ms = |m| t + Duration::from_millis(m);
        let mut a = ScreenAnim::new(
            Clips {
                volume: Some(strip(500)),
                ..Default::default()
            },
            Duration::from_millis(1000),
        );
        assert!(a.volume(t, 10, 20));
        assert_eq!(idx(&a.frame(t).unwrap()), 50);
        assert_eq!(idx(&a.frame(ms(40)).unwrap()), 58); // 2 steps × (1 + 50/16)
                                                        // A new change while rolling continues from the current position.
        assert!(a.volume(ms(40), 20, 30));
        assert_eq!(idx(&a.frame(ms(80)).unwrap()), 70);
        assert_eq!(idx(&a.frame(ms(1000)).unwrap()), 150); // reached 30
        assert!(a.frame(ms(1900)).is_some());
        assert!(a.frame(ms(2100)).is_none()); // 1 s hold after settling at 1000
        assert!(!a.active());
    }

    #[test]
    fn missing_clips_report_fallback_and_clip_plays_once() {
        let t = Instant::now();
        let mut a = ScreenAnim::new(Clips::default(), Duration::from_millis(500));
        assert!(!a.volume(t, 0, 10));
        assert!(!a.sound_muted(t));
        let mut a = ScreenAnim::new(
            Clips {
                mic_mute: Some(strip(3)),
                ..Default::default()
            },
            Duration::from_millis(500),
        );
        assert!(a.mic(t, true));
        assert_eq!(idx(&a.frame(t + Duration::from_millis(45)).unwrap()), 2);
        assert!(a.frame(t + Duration::from_millis(61)).is_none());
    }
}
