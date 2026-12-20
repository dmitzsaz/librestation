//! Transport clips from the device and a separate, live speaker-driven ring.
//! mediad owns transport semantics. Rendering never issues a player command.

use crate::spectrum::Levels;
use ls_hal::frame::{Rgb, RingFrame, ScreenFrame, RING_LEDS};
use ls_hal::ledclip::{RingClip, ScreenClip};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::io;
use std::path::Path;
use std::time::{Duration, Instant};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Action {
    Pause,
    Resume,
    Next,
    Previous,
}

#[derive(Deserialize)]
pub struct Update {
    pub playing: bool,
    pub action: Option<Action>,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Style {
    Off,
    #[default]
    Auto,
    Ball,
    Blink,
    Disco,
    Polar,
}

const STYLES: [Style; 4] = [Style::Ball, Style::Blink, Style::Disco, Style::Polar];

// Only the selected mode survives a restart. Playback and the effect in auto are transient.
#[derive(Deserialize, Serialize)]
struct Preference {
    style: Style,
}

fn saved_style(path: &str) -> Option<Style> {
    let data = match std::fs::read(path) {
        Ok(data) => data,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return None,
        Err(e) => {
            log::warn!("music ring state {path}: {e}");
            return None;
        }
    };
    match serde_json::from_slice::<Preference>(&data) {
        Ok(p) => Some(p.style),
        Err(e) => {
            log::warn!("music ring state {path}: {e}");
            None
        }
    }
}

/// Publish mode and effective preset independently of the 50 Hz LED frames.
#[derive(Clone, Copy, PartialEq, Eq, Serialize)]
pub struct Status {
    style: Style,
    effect: Style,
    playing: bool,
}

#[derive(Default)]
struct Clips {
    screen: Option<ScreenClip>,
    ring: Option<RingClip>,
}

impl Clips {
    fn load(dir: &Path, action: Action) -> Self {
        let (screen, ring) = match action {
            Action::Pause => ("Pause", "pause"),
            Action::Resume => ("Resume", "continue"),
            Action::Next => ("Next", "next_track"),
            Action::Previous => ("Previous", "previous_track"),
        };
        let screen = ScreenClip::load(dir.join(format!("media/{screen}.led")))
            .map_err(|e| log::warn!("music screen: {e}"))
            .ok();
        let ring = dir.parent().and_then(|root| {
            RingClip::load(root.join(format!("ring/player_{ring}.led")))
                .map_err(|e| log::warn!("music ring: {e}"))
                .ok()
        });
        Self { screen, ring }
    }
}

pub struct Music {
    clips: [Clips; 4],
    cue: Option<(Action, Instant)>,
    pub playing: bool,
    pub style: Style,
    state_file: Option<String>,
    index: usize,
    palettes: [Palette; 4],
    motion: Motion,
}

impl Music {
    pub fn new(screen_dir: Option<&str>, default: Style, state_file: Option<&str>) -> Self {
        let dir = screen_dir.map(Path::new);
        let clips = [
            Action::Pause,
            Action::Resume,
            Action::Next,
            Action::Previous,
        ]
        .map(|a| dir.map(|d| Clips::load(d, a)).unwrap_or_default());
        let config = dir
            .and_then(Path::parent)
            .and_then(Path::parent)
            .and_then(|p| std::fs::read(p.join("quasar.cfg")).ok())
            .and_then(|data| serde_json::from_slice::<Value>(&data).ok())
            .unwrap_or_default();
        let presets = &config["maind"]["spectrogramAnimation"]["presets"];
        let palettes =
            ["ball", "blink", "disco", "polar"].map(|name| Palette::from_preset(&presets[name]));
        log::info!(
            "music: {} screen clips, {} ring clips, {} device palettes",
            clips.iter().filter(|c| c.screen.is_some()).count(),
            clips.iter().filter(|c| c.ring.is_some()).count(),
            palettes.iter().filter(|p| !p.0.is_empty()).count()
        );
        Self {
            clips,
            cue: None,
            playing: false,
            style: state_file.and_then(saved_style).unwrap_or(default),
            state_file: state_file.map(str::to_owned),
            index: 0,
            palettes,
            motion: Motion::default(),
        }
    }

    pub fn set_style(&mut self, style: Style) -> io::Result<()> {
        // Acknowledge only after the choice is durable, even when selecting the default.
        if let Some(path) = &self.state_file {
            ls_ipc::write_atomic(path, &serde_json::to_vec(&Preference { style })?)?;
        }
        if self.style != style {
            self.style = style;
            self.index = 0;
            self.motion = Motion::default();
        }
        Ok(())
    }

    pub fn status(&self) -> Status {
        Status {
            style: self.style,
            effect: self.effect(),
            playing: self.playing,
        }
    }

    pub fn update(&mut self, now: Instant, update: Update) {
        self.playing = update.playing;
        if !self.playing {
            self.motion = Motion::default();
        }
        if let Some(action) = update.action {
            if self.style == Style::Auto {
                match action {
                    Action::Next => self.index = (self.index + 1) % STYLES.len(),
                    Action::Previous => self.index = (self.index + STYLES.len() - 1) % STYLES.len(),
                    _ => {}
                }
            }
            self.cue = Some((action, now));
        }
    }

    pub fn disconnected(&mut self) {
        self.playing = false;
        self.cue = None;
        self.motion = Motion::default();
    }

    pub fn effect(&self) -> Style {
        if self.style == Style::Auto {
            STYLES[self.index]
        } else {
            self.style
        }
    }

    pub fn render(
        &mut self,
        now: Instant,
        sample: Option<(Instant, Levels)>,
    ) -> (Option<ScreenFrame>, RingFrame) {
        let mut screen = None;
        let mut ring = None;
        if let Some((action, start)) = self.cue {
            let at = now.duration_since(start).as_millis() as u64;
            let clips = &self.clips[action as usize];
            screen = clips.screen.as_ref().and_then(|c| c.frame_at(at)).cloned();
            ring = clips.ring.as_ref().and_then(|c| c.frame_at(at)).cloned();
            if screen.is_none() && ring.is_none() {
                self.cue = None;
            }
        }
        if self.style == Style::Off {
            return (screen, RingFrame::default());
        }
        let frame = ring.unwrap_or_else(|| {
            let Some((_, levels)) = sample.filter(|(t, _)| {
                self.playing && now.duration_since(*t) < Duration::from_millis(200)
            }) else {
                self.motion = Motion::default();
                return RingFrame::default();
            };
            let effect = self.effect();
            let idx = STYLES.iter().position(|&s| s == effect).unwrap_or_default();
            self.motion.draw(now, levels, effect, &self.palettes[idx])
        });
        (screen, frame)
    }
}

// Read hue stops and their durations from the installed preset, without depending
// on Quasar executables or retaining the rest of the device configuration.
#[derive(Default)]
struct Palette(Vec<(f32, [f32; 2])>);

impl Palette {
    fn from_preset(preset: &Value) -> Self {
        let points = preset
            .pointer("/colors/colorPoints")
            .or_else(|| preset.pointer("/segments/colors/colorPoints"));
        let mut palette = Self::default();
        for p in points.and_then(Value::as_array).into_iter().flatten() {
            let Some(h) = p["colors"][0].as_f64() else {
                continue;
            };
            let other = p["colors"][1].as_f64().unwrap_or(h);
            let seconds = p["duration"].as_u64().unwrap_or(10000).clamp(100, 60000) as f32 / 1000.;
            palette.0.push((
                seconds,
                [h.rem_euclid(360.) as f32, other.rem_euclid(360.) as f32],
            ));
        }
        palette
    }

    fn hues(&self, t: f32) -> [f32; 2] {
        if self.0.is_empty() {
            return [245. + t * 9., 320. + t * 9.];
        }
        let mut at = t % self.0.iter().map(|p| p.0).sum::<f32>();
        for (i, &(seconds, from)) in self.0.iter().enumerate() {
            if at < seconds {
                let to = self.0[(i + 1) % self.0.len()].1;
                let k = (1. - (seconds - at)).max(0.);
                return std::array::from_fn(|j| {
                    from[j] + ((to[j] - from[j] + 180.).rem_euclid(360.) - 180.) * k
                });
            }
            at -= seconds;
        }
        self.0[0].1
    }
}

#[derive(Default)]
struct Motion {
    last: Option<Instant>,
    elapsed: f32,
    peak: f32,
    level: Levels,
    phase: f32,
}

impl Motion {
    fn draw(
        &mut self,
        now: Instant,
        levels: Levels,
        effect: Style,
        palette: &Palette,
    ) -> RingFrame {
        let dt = self
            .last
            .replace(now)
            .map_or(0.04, |t| now.duration_since(t).as_secs_f32().min(0.1));
        self.elapsed += dt;
        // Adapt to mastering and playback gain, with a noise floor, quick attack
        // and a slower release. Integrate with elapsed time even on extra IPC ticks.
        self.peak = (self.peak * (-dt / 2.).exp())
            .max(0.0004)
            .max(levels.into_iter().fold(0., f32::max));
        for (v, input) in self.level.iter_mut().zip(levels) {
            let target = ((input - 0.00006).max(0.) / self.peak).sqrt();
            let tau = if target > *v { 0.025 } else { 0.12 };
            *v += (target - *v) * (1. - (-dt / tau).exp());
        }
        let energy = self.level.into_iter().fold(0., f32::max);
        let bass = self.level[0].max(self.level[1]);
        self.phase = (self.phase + dt * (0.06 + 0.27 * bass * bass)).fract();
        let [h, other] = palette.hues(self.elapsed);
        let mut frame = RingFrame::default();
        for (i, pixel) in frame.px.iter_mut().enumerate() {
            let pos = i as f32 / RING_LEDS as f32;
            let x = (pos - self.phase).rem_euclid(1.);
            let (hue, light) = match effect {
                Style::Ball => {
                    // One soft-edged comet, expanding with the low end.
                    let d = x.min(1. - x) / (0.09 + 0.13 * bass);
                    (h, (1. - d * d).max(0.) * energy)
                }
                Style::Blink => {
                    // Nine mirrored pairs of two-LED spectrum bars.
                    let band = i.min(RING_LEDS - 1 - i) / 2;
                    (h + 6. * band as f32, self.level[band].powi(2))
                }
                Style::Disco => {
                    let segment = (x * 3.).fract();
                    let d = segment.min(1. - segment);
                    (h + 40. * (x * 3.).floor(), (1. - d * 4.5).max(0.) * energy)
                }
                Style::Polar => {
                    // Two opposing washes split into five frequency regions.
                    let k = 0.5 + 0.5 * (std::f32::consts::TAU * x).cos();
                    let band = (k * 4.).round() as usize * 2;
                    (
                        h + ((other - h + 180.).rem_euclid(360.) - 180.) * k,
                        (0.2 * energy + 0.8 * self.level[band]) * (0.4 + 0.6 * (2. * k - 1.).abs()),
                    )
                }
                Style::Off | Style::Auto => unreachable!(),
            };
            *pixel = rgb(hue, light);
        }
        frame
    }
}

fn rgb(hue: f32, light: f32) -> Rgb {
    [0., 4., 2.].map(|offset| {
        let k = (hue / 60. + offset).rem_euclid(6.);
        let channel = ((k - 3.).abs() - 1.).clamp(0., 1.);
        (225. * light * (0.06 + 0.94 * channel)).round() as u8
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::spectrum::BANDS;
    use serde_json::json;

    #[test]
    fn restore_only_the_selected_mode_and_fall_back_on_bad_state() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("music.json");
        let start = |default| Music::new(None, default, Some(path.to_str().unwrap()));
        let mut m = start(Style::Disco);
        assert_eq!(m.style, Style::Disco);
        m.set_style(Style::Disco).unwrap();
        assert_eq!(start(Style::Auto).style, Style::Disco);
        m.set_style(Style::Off).unwrap();
        assert_eq!(start(Style::Auto).style, Style::Off);
        m.set_style(Style::Auto).unwrap();
        m.update(
            Instant::now(),
            Update {
                playing: true,
                action: Some(Action::Next),
            },
        );
        assert_eq!(m.effect(), Style::Blink);
        let restored = start(Style::Off);
        assert_eq!(restored.style, Style::Auto);
        assert_eq!(restored.effect(), Style::Ball);
        assert!(!restored.playing);
        std::fs::write(&path, br#"{"style":"invalid"}"#).unwrap();
        assert_eq!(start(Style::Polar).style, Style::Polar);
        dir.close().unwrap();
        assert!(m.set_style(Style::Off).is_err());
        assert_eq!(m.style, Style::Auto);
    }

    #[test]
    fn auto_cycles_both_ways_and_restarts_only_when_entering_auto() {
        use Action::*;
        use Style::*;
        let mut m = Music::new(None, Auto, None);
        let step = |m: &mut Music, action| {
            m.update(
                Instant::now(),
                Update {
                    playing: action != Pause,
                    action: Some(action),
                },
            );
            m.effect()
        };
        assert_eq!(m.effect(), Ball);
        for expected in [Blink, Disco, Polar, Ball] {
            assert_eq!(step(&mut m, Next), expected);
            assert_eq!(step(&mut m, Pause), expected);
            assert_eq!(step(&mut m, Resume), expected);
            m.set_style(Auto).unwrap();
            assert_eq!(m.effect(), expected);
        }
        for expected in [Polar, Disco, Blink, Ball, Polar] {
            assert_eq!(step(&mut m, Previous), expected);
        }
        for style in [Ball, Blink, Disco, Polar, Off] {
            m.set_style(style).unwrap();
            assert_eq!(step(&mut m, Previous), style);
            assert_eq!(step(&mut m, Next), style);
        }
        m.set_style(Auto).unwrap();
        assert_eq!(
            serde_json::to_value(m.status()).unwrap(),
            json!({"style":"auto","effect":"ball","playing":true})
        );
    }

    #[test]
    fn one_shots_are_independent_and_do_not_restart_on_sync() {
        let t = Instant::now();
        let mut m = Music::new(None, Style::Auto, None);
        let mut frame = ScreenFrame::default();
        frame.px[2] = 128;
        let ring = RingFrame::fill([1, 2, 3]);
        m.clips[Action::Next as usize] = Clips {
            screen: Some(ScreenClip {
                frames: vec![frame.clone()],
                ms: vec![90],
            }),
            ring: Some(RingClip {
                frames: vec![ring.clone()],
                ms: vec![30],
            }),
        };
        m.update(
            t,
            Update {
                playing: true,
                action: Some(Action::Next),
            },
        );
        assert_eq!(m.effect(), Style::Blink);
        assert_eq!(m.render(t, None), (Some(frame.clone()), ring));
        let later = t + Duration::from_millis(40);
        m.update(
            later,
            Update {
                playing: true,
                action: None,
            },
        );
        assert_eq!(m.render(later, None), (Some(frame), RingFrame::default()));
        assert!(m.render(t + Duration::from_millis(90), None).0.is_none());
        m.update(
            later,
            Update {
                playing: true,
                action: Some(Action::Previous),
            },
        );
        assert_eq!(m.effect(), Style::Ball);
        assert_eq!(m.render(later, None), (None, RingFrame::default()));
    }

    #[test]
    fn all_effects_react_and_go_dark_without_live_music() {
        let t = Instant::now();
        for style in STYLES {
            let mut m = Music::new(None, style, None);
            let audio = Some((t, [0.2; BANDS]));
            assert_eq!(m.render(t, audio).1, RingFrame::default());
            m.update(
                t,
                Update {
                    playing: true,
                    action: None,
                },
            );
            assert_eq!(m.render(t, Some((t, [0.; BANDS]))).1, RingFrame::default());
            let lit = m.render(t + Duration::from_millis(40), audio).1;
            assert_ne!(lit, RingFrame::default(), "{style:?}");
            let later = t + Duration::from_millis(100);
            let quiet = m.render(later, Some((later, [0.001; BANDS]))).1;
            assert_ne!(lit, quiet);
            assert_eq!(
                m.render(t + Duration::from_secs(1), audio).1,
                RingFrame::default()
            );
            m.disconnected();
            assert_eq!(m.render(later, audio).1, RingFrame::default());
        }
    }

    #[test]
    fn firmware_palette_blends_across_red_and_wraps() {
        let p = Palette::from_preset(&json!({"segments":{"colors":{"colorPoints":[
            {"duration":2000,"colors":[350]}, {"duration":2000,"colors":[10,80]}
        ]}}}));
        assert_eq!(p.hues(1.5)[0], 360.);
        assert_eq!(p.hues(4.), [350., 350.]);
        assert_eq!(rgb(0., 1.), [225, 14, 14]);
        assert_eq!(rgb(120., 1.), [14, 225, 14]);
    }
}
