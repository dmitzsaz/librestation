//! Ring indication. Layers, highest first:
//!
//! 1. transient overlay (volume level, errors) — expires by itself;
//! 2. ringing alarm or timer — pulsing orange;
//! 3. assistant state set by the assistant (`listening`, `processing`, `speaking`, `error`);
//! 4. microphones muted — steady red;
//! 5. music clips and visualization, otherwise off.
//!
//! "Do not disturb" turns 4–5 off; 1–3 are reactions to the user and stay unless
//! `dnd.feedback` is off, in which case the ring stays dark.

use ls_hal::frame::{Rgb, RingFrame};
use ls_hal::gfx;
use serde::{Deserialize, Serialize};
use std::time::{Duration, Instant};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AssistantState {
    Idle,
    /// Wake word heard / button pressed, waiting for speech.
    Listening,
    /// Speech captured, waiting for the answer.
    Processing,
    /// Assistant audio is playing.
    Speaking,
    Error,
}

#[derive(Debug, Clone)]
enum Overlay {
    Volume { fraction: f32, muted: bool },
    Flash { color: Rgb },
}

pub struct Ring {
    assistant: AssistantState,
    assistant_since: Instant,
    /// Error state falls back to idle by itself.
    error_until: Option<Instant>,
    mic_muted: bool,
    overlay: Option<(Overlay, Instant)>,
    alarm_since: Option<Instant>,
    dnd: bool,
    dnd_feedback: bool,
}

pub const COLOR_VOLUME: Rgb = [200, 200, 200];
pub const COLOR_MUTE: Rgb = [255, 0, 0];
pub const COLOR_LISTEN: Rgb = [90, 60, 255];
pub const COLOR_PROCESS: Rgb = [140, 60, 255];
pub const COLOR_SPEAK: Rgb = [60, 120, 255];
pub const COLOR_ERROR: Rgb = [255, 40, 0];
pub const COLOR_ALARM: Rgb = [255, 110, 0];
pub const COLOR_DND_ON: Rgb = [70, 0, 140];
pub const COLOR_DND_OFF: Rgb = [140, 140, 140];

impl Ring {
    pub fn new(now: Instant) -> Self {
        Ring {
            assistant: AssistantState::Idle,
            assistant_since: now,
            error_until: None,
            mic_muted: false,
            overlay: None,
            alarm_since: None,
            dnd: false,
            dnd_feedback: true,
        }
    }

    pub fn set_assistant(&mut self, now: Instant, s: AssistantState) {
        if s != self.assistant {
            self.assistant = s;
            self.assistant_since = now;
        }
        self.error_until = (s == AssistantState::Error).then(|| now + Duration::from_secs(2));
    }

    pub fn assistant(&self) -> AssistantState {
        self.assistant
    }

    pub fn set_mic_muted(&mut self, m: bool) {
        self.mic_muted = m;
    }

    pub fn show_volume(&mut self, until: Instant, level: u8, muted: bool) {
        self.overlay = Some((
            Overlay::Volume {
                fraction: level as f32 / 100.0,
                muted,
            },
            until,
        ));
    }

    pub fn set_dnd(&mut self, on: bool, feedback: bool) {
        self.dnd = on;
        self.dnd_feedback = feedback;
    }

    pub fn set_alarm(&mut self, since: Option<Instant>) {
        self.alarm_since = since;
    }

    pub fn flash(&mut self, until: Instant, color: Rgb) {
        self.overlay = Some((Overlay::Flash { color }, until));
    }

    pub fn render(&mut self, now: Instant, music: RingFrame) -> RingFrame {
        if self.overlay.as_ref().is_some_and(|(_, t)| *t <= now) {
            self.overlay = None;
        }
        if self.error_until.is_some_and(|t| t <= now) {
            self.error_until = None;
            self.assistant = AssistantState::Idle;
        }
        if self.dnd && !self.dnd_feedback {
            return RingFrame::default();
        }
        if let Some((o, _)) = &self.overlay {
            return match *o {
                Overlay::Volume { muted: true, .. } => gfx::ring_level(1.0, [60, 0, 0]),
                Overlay::Volume { fraction, .. } => gfx::ring_level(fraction, COLOR_VOLUME),
                Overlay::Flash { color } => RingFrame::fill(color),
            };
        }
        if let Some(since) = self.alarm_since {
            let t = now.duration_since(since).as_secs_f32();
            let k = 0.65 + 0.35 * (t * 2.0 * std::f32::consts::PI).cos();
            return RingFrame::fill(COLOR_ALARM).scaled(k);
        }
        let t = now.duration_since(self.assistant_since).as_secs_f32();
        match self.assistant {
            AssistantState::Listening => {
                // Slow breathing, full ring.
                let k = 0.55 + 0.45 * (t * 2.0 * std::f32::consts::PI * 0.8).cos();
                RingFrame::fill(COLOR_LISTEN).scaled(k)
            }
            AssistantState::Processing => {
                gfx::ring_arc((t * 36.0 * 1.2) % 36.0, 10.0, COLOR_PROCESS)
            }
            AssistantState::Speaking => {
                let k = 0.7 + 0.3 * (t * 2.0 * std::f32::consts::PI * 2.0).sin().abs();
                RingFrame::fill(COLOR_SPEAK).scaled(k)
            }
            AssistantState::Error => RingFrame::fill(COLOR_ERROR),
            AssistantState::Idle if self.dnd => RingFrame::default(),
            AssistantState::Idle if self.mic_muted => RingFrame::fill(COLOR_MUTE).scaled(0.6),
            AssistantState::Idle => music,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn layers() {
        let t0 = Instant::now();
        let mut r = Ring::new(t0);
        let music = RingFrame::fill([1, 2, 3]);
        assert_eq!(r.render(t0, music.clone()), music);
        r.set_dnd(true, true);
        assert_eq!(r.render(t0, music.clone()), RingFrame::default());
        r.set_dnd(false, true);
        r.set_mic_muted(true);
        assert_eq!(r.render(t0, music.clone()).px[0][0], 153);
        r.set_assistant(t0, AssistantState::Listening);
        assert!(r.render(t0, music.clone()).px[0][2] > 3);
        r.show_volume(t0 + Duration::from_secs(1), 50, false);
        let f = r.render(t0, music.clone());
        assert_eq!(f.px[0], COLOR_VOLUME);
        assert_eq!(f.px[35], [0, 0, 0]);
        // Overlay gone → listening again.
        assert_ne!(
            r.render(t0 + Duration::from_secs(2), music).px[35],
            [0, 0, 0]
        );
    }

    #[test]
    fn error_times_out() {
        let t0 = Instant::now();
        let mut r = Ring::new(t0);
        r.set_assistant(t0, AssistantState::Error);
        assert_eq!(r.render(t0, RingFrame::default()).px[0], COLOR_ERROR);
        r.render(t0 + Duration::from_secs(3), RingFrame::default());
        assert_eq!(r.assistant(), AssistantState::Idle);
    }
}
