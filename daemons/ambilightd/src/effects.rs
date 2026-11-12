//! Effects and smooth transitions.

use ls_hal::frame::{AmbientFrame, Rgbw, AMBIENT_ZONES};
use serde::{Deserialize, Serialize};
use std::time::{Duration, Instant};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Effect {
    Static,
    Breathe,
    Rainbow,
    Candle,
}

impl Effect {
    pub fn next(self) -> Effect {
        match self {
            Effect::Static => Effect::Breathe,
            Effect::Breathe => Effect::Rainbow,
            Effect::Rainbow => Effect::Candle,
            Effect::Candle => Effect::Static,
        }
    }
    fn animated(self) -> bool {
        self != Effect::Static
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct State {
    pub on: bool,
    pub color: Rgbw,
    pub brightness: f32,
    pub effect: Effect,
}

impl Default for State {
    fn default() -> Self {
        State {
            on: false,
            color: [255, 120, 40, 0],
            brightness: 0.6,
            effect: Effect::Static,
        }
    }
}

fn hsv(h: f32) -> [u8; 3] {
    let h = h.rem_euclid(1.0) * 6.0;
    let x = 1.0 - (h % 2.0 - 1.0).abs();
    let (r, g, b) = match h as u32 {
        0 => (1.0, x, 0.0),
        1 => (x, 1.0, 0.0),
        2 => (0.0, 1.0, x),
        3 => (0.0, x, 1.0),
        4 => (x, 0.0, 1.0),
        _ => (1.0, 0.0, x),
    };
    [(r * 255.0) as u8, (g * 255.0) as u8, (b * 255.0) as u8]
}

/// Cheap deterministic flicker.
fn noise(t: f32, zone: usize) -> f32 {
    let s = (t * 7.3 + zone as f32 * 1.7).sin() * 0.5
        + (t * 13.1 + zone as f32 * 0.9).sin() * 0.3
        + (t * 3.7).sin() * 0.2;
    0.75 + 0.25 * s
}

pub fn render_state(st: &State, t: f32) -> AmbientFrame {
    if !st.on || st.brightness <= 0.0 {
        return AmbientFrame::default();
    }
    let scale = |c: Rgbw, k: f32| c.map(|v| (v as f32 * k).round().clamp(0.0, 255.0) as u8);
    let b = st.brightness;
    let mut f = AmbientFrame::default();
    for (i, px) in f.px.iter_mut().enumerate() {
        *px = match st.effect {
            Effect::Static => scale(st.color, b),
            Effect::Breathe => scale(
                st.color,
                b * (0.35 + 0.65 * (0.5 + 0.5 * (t * 2.0 * std::f32::consts::PI / 4.0).sin())),
            ),
            Effect::Rainbow => {
                let [r, g, bl] = hsv(t / 12.0 + i as f32 / AMBIENT_ZONES as f32);
                scale([r, g, bl, 0], b)
            }
            Effect::Candle => scale(st.color, b * noise(t, i)),
        };
    }
    f
}

/// Crossfades from whatever was shown to the new state.
pub struct Renderer {
    epoch: Instant,
    target: State,
    from: Option<(AmbientFrame, Instant, Duration)>,
    last: AmbientFrame,
}

impl Renderer {
    pub fn new(now: Instant, initial: State) -> Self {
        Renderer {
            epoch: now,
            last: render_state(&initial, 0.0),
            target: initial,
            from: None,
        }
    }

    pub fn target(&self) -> &State {
        &self.target
    }

    pub fn set(&mut self, now: Instant, st: State, transition: Duration) {
        self.from = (!transition.is_zero()).then(|| (self.last.clone(), now, transition));
        self.target = st;
    }

    pub fn animating(&self, now: Instant) -> bool {
        (self.target.on && self.target.effect.animated())
            || self.from.as_ref().is_some_and(|(_, t, d)| now < *t + *d)
    }

    pub fn frame(&mut self, now: Instant) -> AmbientFrame {
        let t = now.duration_since(self.epoch).as_secs_f32();
        let target = render_state(&self.target, t);
        let out = match &self.from {
            Some((from, start, dur)) if now < *start + *dur => {
                let k = now.duration_since(*start).as_secs_f32() / dur.as_secs_f32();
                let k = k * k * (3.0 - 2.0 * k); // smoothstep
                let mut f = AmbientFrame::default();
                for i in 0..AMBIENT_ZONES {
                    for c in 0..4 {
                        let a = from.px[i][c] as f32;
                        let b = target.px[i][c] as f32;
                        f.px[i][c] = (a + (b - a) * k).round() as u8;
                    }
                }
                f
            }
            _ => {
                self.from = None;
                target
            }
        };
        self.last = out.clone();
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn off_is_black_static_is_scaled() {
        assert_eq!(
            render_state(&State::default(), 0.0),
            AmbientFrame::default()
        );
        let st = State {
            on: true,
            color: [200, 100, 0, 0],
            brightness: 0.5,
            effect: Effect::Static,
        };
        assert_eq!(render_state(&st, 3.0).px[5], [100, 50, 0, 0]);
    }

    #[test]
    fn transition_is_smooth() {
        let t0 = Instant::now();
        let mut r = Renderer::new(t0, State::default());
        let on = State {
            on: true,
            color: [200, 0, 0, 0],
            brightness: 1.0,
            effect: Effect::Static,
        };
        r.set(t0, on, Duration::from_millis(1000));
        assert!(r.animating(t0));
        let mid = r.frame(t0 + Duration::from_millis(500)).px[0][0];
        assert!(mid > 50 && mid < 150, "{mid}");
        assert_eq!(r.frame(t0 + Duration::from_millis(1100)).px[0][0], 200);
        assert!(!r.animating(t0 + Duration::from_millis(1200)));
    }

    #[test]
    fn rainbow_varies_across_zones() {
        let st = State {
            on: true,
            effect: Effect::Rainbow,
            brightness: 1.0,
            ..Default::default()
        };
        let f = render_state(&st, 0.0);
        assert_ne!(f.px[0], f.px[6]);
    }
}
