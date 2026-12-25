//! Raw evdev events → gestures, following the stock `maind` (docs/research/orion-input.md):
//!
//! * touch ring: 10 sensor sectors; `ABS_MT_SLOT` selects a sector, `ABS_MT_POSITION_X` = 0/1
//!   says whether it is touched. One touched sector `i` = position `2i`, two neighbours = the
//!   odd position between them → 20 positions per turn; anything else = no position. Movement
//!   is the shortest signed circular distance (increasing index = louder); `ABS_X`,
//!   `ABS_MT_TRACKING_ID` and `BTN_TOUCH` are ignored, as in the stock code;
//! * buttons: short / long (per-button hold time) / double (only where configured) and chords;
//! * `KEY_MUTE` (microphone button) as button `mute`; `SW_MUTE_DEVICE` = 1 → microphones off.

use ls_hal::input::{self as ev, DevKind, RawEvent};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::time::{Duration, Instant};

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Gesture {
    Short(String),
    Long(String),
    Double(String),
    /// Volume keys (remote): positive = louder, in configured steps.
    VolumeSteps(i32),
    /// Touch ring movement in ring positions (20 per turn); positive = increasing sector index.
    Ring(i32),
    MicMute(bool),
    /// Index into the configured combos: all of its buttons held together for its hold time.
    Combo(usize),
}

struct Press {
    since: Instant,
    /// Set when the long press fired or the press became part of a chord: the release and
    /// the long timer are then silent.
    long_fired: bool,
    /// Consumed by the caller (it silenced a ringing timer): no gesture at all, combos included.
    consumed: bool,
}

/// Buttons held together; fires once per hold.
pub const RING_SECTORS: usize = 10;
/// Positions per turn (two per sector).
pub const RING_POSITIONS: i32 = 2 * RING_SECTORS as i32;

/// Stock decoding: one touched sector `i` → `2i`, two neighbours → the odd position between
/// them, otherwise −1 (no usable touch).
pub fn ring_position(s: &[bool; RING_SECTORS]) -> i32 {
    let on: Vec<i32> = (0..RING_SECTORS as i32)
        .filter(|&i| s[i as usize])
        .collect();
    match on.as_slice() {
        [i] => 2 * i,
        [a, b] if b - a == 1 => 2 * a + 1,
        [0, 9] => 19,
        _ => -1,
    }
}

/// Shortest signed circular distance; 0 when either end is not a position (so a new touch
/// never jumps from the previous one). Ties keep `new − old`, as in the stock code.
pub fn ring_delta(old: i32, new: i32) -> i32 {
    if old < 0 || new < 0 {
        return 0;
    }
    let d = new - old;
    let alt = if d > 0 {
        d - RING_POSITIONS
    } else {
        d + RING_POSITIONS
    };
    if alt.abs() < d.abs() {
        alt
    } else {
        d
    }
}

pub struct Combo {
    pub buttons: Vec<String>,
    pub hold: Duration,
}

pub struct Gestures {
    keymap: BTreeMap<u16, String>,
    long: Duration,
    double: Duration,
    /// Buttons with a configured double-press action (their short press is delayed).
    double_enabled: HashSet<String>,
    pressed: HashMap<String, Press>,
    pending_short: Option<(String, Instant)>,
    /// Hold times differing from `long` (stock: action ~1.6 s, mic button 5 s).
    long_overrides: HashMap<String, Duration>,
    ring: [bool; RING_SECTORS],
    slot: Option<usize>,
    ring_pos: i32,
    combos: Vec<Combo>,
    combos_fired: HashSet<usize>,
    /// Volume keys held now, and those whose press was consumed (autorepeat ignored too).
    volume_held: HashSet<String>,
    volume_consumed: HashSet<String>,
}

impl Gestures {
    pub fn new(
        keymap: BTreeMap<u16, String>,
        long: Duration,
        double: Duration,
        double_enabled: HashSet<String>,
    ) -> Self {
        Gestures {
            keymap,
            long,
            double,
            double_enabled,
            pressed: HashMap::new(),
            pending_short: None,
            long_overrides: HashMap::new(),
            ring: [false; RING_SECTORS],
            slot: None,
            ring_pos: -1,
            combos: Vec::new(),
            combos_fired: HashSet::new(),
            volume_held: HashSet::new(),
            volume_consumed: HashSet::new(),
        }
    }

    pub fn with_combos(mut self, combos: Vec<Combo>) -> Self {
        self.combos = combos;
        self
    }

    pub fn with_long(mut self, button: &str, hold: Duration) -> Self {
        self.long_overrides.insert(button.to_string(), hold);
        self
    }

    pub fn feed(&mut self, e: RawEvent, now: Instant) -> Vec<Gesture> {
        let mut out = Vec::new();
        match (e.dev, e.ty, e.code) {
            (_, ev::EV_SYN, ev::SYN_DROPPED) => self.reset(),
            (DevKind::MuteSwitch, ev::EV_SW, ev::SW_MUTE_DEVICE) => {
                out.push(Gesture::MicMute(e.value != 0))
            }
            (DevKind::MuteSwitch, ev::EV_KEY, ev::KEY_MUTE) => {
                self.key("mute", e.value, now, &mut out)
            }
            (_, ev::EV_KEY, ev::BTN_TOUCH) => {}
            (_, ev::EV_KEY, code) => {
                if let Some(name) = self.keymap.get(&code).cloned() {
                    self.key(&name, e.value, now, &mut out);
                } else {
                    log::debug!("unmapped key {code} value {}", e.value);
                }
            }
            (DevKind::Panel, ev::EV_ABS, ev::ABS_MT_SLOT) => {
                self.slot = usize::try_from(e.value).ok().filter(|&s| s < RING_SECTORS);
            }
            (DevKind::Panel, ev::EV_ABS, ev::ABS_MT_POSITION_X) => {
                if let (Some(s), 0 | 1) = (self.slot, e.value) {
                    self.ring[s] = e.value == 1;
                    let pos = ring_position(&self.ring);
                    let d = ring_delta(self.ring_pos, pos);
                    self.ring_pos = pos;
                    if d != 0 {
                        out.push(Gesture::Ring(d));
                    }
                }
            }
            _ => {}
        }
        out
    }

    fn key(&mut self, name: &str, value: i32, now: Instant, out: &mut Vec<Gesture>) {
        match name {
            "volume_up" | "volume_down" => {
                match value {
                    0 => {
                        self.volume_held.remove(name);
                        self.volume_consumed.remove(name);
                        return;
                    }
                    1 => {
                        self.volume_held.insert(name.to_string());
                        self.volume_consumed.remove(name);
                    }
                    _ => {}
                }
                if !self.volume_consumed.contains(name) {
                    // 1 = press, 2 = autorepeat
                    out.push(Gesture::VolumeSteps(if name == "volume_up" {
                        1
                    } else {
                        -1
                    }));
                }
            }
            _ => match value {
                1 => {
                    // A second button while another is held starts a chord: none of the
                    // buttons involved produces its own short/long/double gesture.
                    let chord = !self.pressed.is_empty();
                    if chord {
                        self.pressed.values_mut().for_each(|p| p.long_fired = true);
                        self.pending_short
                            .take_if(|(pn, _)| self.pressed.contains_key(pn));
                    }
                    self.pressed.insert(
                        name.to_string(),
                        Press {
                            since: now,
                            long_fired: chord,
                            consumed: false,
                        },
                    );
                }
                0 => {
                    let Some(p) = self.pressed.remove(name) else {
                        return;
                    };
                    let pressed = &self.pressed;
                    self.combos_fired.retain(|&i| {
                        self.combos[i]
                            .buttons
                            .iter()
                            .all(|b| pressed.contains_key(b))
                    });
                    if p.long_fired {
                        return;
                    }
                    // A button that is a single-button combo of its own: its ordinary long press
                    // is decided on release (held past `long` but released before the combo).
                    if self.solo_combo(name) && now.duration_since(p.since) >= self.long_for(name) {
                        out.push(Gesture::Long(name.into()));
                        return;
                    }
                    if !self.double_enabled.contains(name) {
                        out.push(Gesture::Short(name.into()));
                    } else if let Some((pn, _)) = self.pending_short.take_if(|(pn, _)| pn == name) {
                        out.push(Gesture::Double(pn));
                    } else {
                        self.flush_pending(out);
                        self.pending_short = Some((name.into(), now + self.double));
                    }
                }
                _ => {}
            },
        }
    }

    fn long_for(&self, name: &str) -> Duration {
        self.long_overrides.get(name).copied().unwrap_or(self.long)
    }

    fn solo_combo(&self, name: &str) -> bool {
        self.combos
            .iter()
            .any(|c| c.buttons.len() == 1 && c.buttons[0] == name)
    }

    /// The buttons held now produce nothing more until released (no short/long/double, no
    /// combo); a pending short press is dropped too.
    pub fn consume_held(&mut self) {
        for p in self.pressed.values_mut() {
            p.long_fired = true;
            p.consumed = true;
        }
        self.volume_consumed
            .extend(self.volume_held.iter().cloned());
        self.pending_short = None;
    }

    /// Forgets all state after the kernel dropped events (`SYN_DROPPED`): held buttons and
    /// ring contacts may have been released meanwhile. A button still held then releases
    /// silently.
    fn reset(&mut self) {
        self.pressed.clear();
        self.volume_held.clear();
        self.volume_consumed.clear();
        self.pending_short = None;
        self.combos_fired.clear();
        self.ring = [false; RING_SECTORS];
        self.slot = None;
        self.ring_pos = -1;
    }

    fn flush_pending(&mut self, out: &mut Vec<Gesture>) {
        if let Some((n, _)) = self.pending_short.take() {
            out.push(Gesture::Short(n));
        }
    }

    /// Timers: long presses while held and expired double-press windows.
    pub fn poll(&mut self, now: Instant) -> Vec<Gesture> {
        let mut out = Vec::new();
        let names: Vec<String> = self.pressed.keys().cloned().collect();
        for name in names {
            if self.solo_combo(&name) {
                continue; // decided on release or by the combo
            }
            let long = self.long_for(&name);
            let p = self.pressed.get_mut(&name).unwrap();
            if !p.long_fired && now.duration_since(p.since) >= long {
                p.long_fired = true;
                out.push(Gesture::Long(name));
            }
        }
        if self.pending_short.as_ref().is_some_and(|(_, t)| *t <= now) {
            self.flush_pending(&mut out);
        }
        for (i, c) in self.combos.iter().enumerate() {
            if self.combos_fired.contains(&i) {
                continue;
            }
            // Held since the last of its buttons went down.
            let held = c
                .buttons
                .iter()
                .map(|b| self.pressed.get(b))
                .collect::<Option<Vec<_>>>();
            let Some(held) = held else { continue };
            if held.iter().any(|p| p.consumed) {
                continue;
            }
            let since = held.iter().map(|p| p.since).max();
            if since.is_some_and(|t| now.duration_since(t) >= c.hold) {
                self.combos_fired.insert(i);
                for b in &c.buttons {
                    if let Some(p) = self.pressed.get_mut(b) {
                        p.long_fired = true;
                    }
                }
                out.push(Gesture::Combo(i));
            }
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn g() -> Gestures {
        let mut km = BTreeMap::new();
        km.insert(ev::KEY_VOICECOMMAND, "action".to_string());
        km.insert(ev::KEY_SCREENSAVER, "ambient".to_string());
        km.insert(ev::KEY_VOLUMEUP, "volume_up".to_string());
        Gestures::new(
            km,
            Duration::from_millis(600),
            Duration::from_millis(300),
            ["action".to_string()].into(),
        )
    }
    fn key(code: u16, value: i32) -> RawEvent {
        RawEvent {
            dev: DevKind::Panel,
            ty: ev::EV_KEY,
            code,
            value,
        }
    }

    #[test]
    fn short_double_long() {
        let t = Instant::now();
        let ms = |m| t + Duration::from_millis(m);
        let mut g = g();
        // Ambient has no double action: immediate short.
        assert!(g.feed(key(ev::KEY_SCREENSAVER, 1), t).is_empty());
        assert_eq!(
            g.feed(key(ev::KEY_SCREENSAVER, 0), ms(50)),
            vec![Gesture::Short("ambient".into())]
        );
        // Action short is delayed until the double window passes.
        g.feed(key(ev::KEY_VOICECOMMAND, 1), ms(100));
        assert!(g.feed(key(ev::KEY_VOICECOMMAND, 0), ms(150)).is_empty());
        assert!(g.poll(ms(300)).is_empty());
        assert_eq!(g.poll(ms(460)), vec![Gesture::Short("action".into())]);
        // Double.
        g.feed(key(ev::KEY_VOICECOMMAND, 1), ms(1000));
        g.feed(key(ev::KEY_VOICECOMMAND, 0), ms(1050));
        g.feed(key(ev::KEY_VOICECOMMAND, 1), ms(1150));
        assert_eq!(
            g.feed(key(ev::KEY_VOICECOMMAND, 0), ms(1200)),
            vec![Gesture::Double("action".into())]
        );
        // Long fires while held, release is silent.
        g.feed(key(ev::KEY_VOICECOMMAND, 1), ms(2000));
        assert_eq!(g.poll(ms(2700)), vec![Gesture::Long("action".into())]);
        assert!(g.feed(key(ev::KEY_VOICECOMMAND, 0), ms(2800)).is_empty());
        assert!(g.poll(ms(4000)).is_empty());
    }

    #[test]
    fn ring_protocol_positions_and_wrap() {
        let t = Instant::now();
        let mut g = g();
        let abs = |code, v| RawEvent {
            dev: DevKind::Panel,
            ty: ev::EV_ABS,
            code,
            value: v,
        };
        // Touch one sector, slide to the neighbour (both touched, then only the next one).
        let mut feed = |sector: i32, on: i32| {
            let mut v = g.feed(abs(ev::ABS_MT_SLOT, sector), t);
            v.extend(g.feed(abs(ev::ABS_MT_POSITION_X, on), t));
            v
        };
        assert!(feed(9, 1).is_empty()); // position 18, first contact: no movement
        assert_eq!(feed(0, 1), vec![Gesture::Ring(1)]); // {9,0} → 19
        assert_eq!(feed(9, 0), vec![Gesture::Ring(1)]); // {0} → 0, across the wrap
        assert_eq!(feed(1, 1), vec![Gesture::Ring(1)]); // {0,1} → 1
        assert_eq!(feed(0, 0), vec![Gesture::Ring(1)]); // {1} → 2
        assert!(feed(1, 0).is_empty()); // released: no position
        assert!(feed(5, 1).is_empty()); // new touch elsewhere: no jump
        assert_eq!(feed(4, 1), vec![Gesture::Ring(-1)]); // {4,5} → 9: backwards
                                                         // ABS_X and slots out of range are ignored.
        assert!(g.feed(abs(ev::ABS_X, 3), t).is_empty());
        assert_eq!(
            [
                ring_delta(0, 10),
                ring_delta(10, 0),
                ring_delta(19, 0),
                ring_delta(-1, 4)
            ],
            [10, -10, 1, 0]
        );
        let mut s = [false; RING_SECTORS];
        s[2] = true;
        s[5] = true;
        assert_eq!(ring_position(&s), -1); // non-neighbours
    }

    #[test]
    fn mic_button_long_hold() {
        let t = Instant::now();
        let mut g = g().with_long("mute", Duration::from_secs(5));
        let k = |v| RawEvent {
            dev: DevKind::MuteSwitch,
            ty: ev::EV_KEY,
            code: ev::KEY_MUTE,
            value: v,
        };
        g.feed(k(1), t);
        assert!(g.poll(t + Duration::from_secs(1)).is_empty()); // default 600 ms does not apply
        assert_eq!(
            g.poll(t + Duration::from_secs(5)),
            vec![Gesture::Long("mute".into())]
        );
        assert!(g.feed(k(0), t + Duration::from_secs(6)).is_empty());
    }

    #[test]
    fn chord_combo_suppresses_single_gestures() {
        let t = Instant::now();
        let ms = |m| t + Duration::from_millis(m);
        let mut g = g().with_combos(vec![
            Combo {
                buttons: vec!["action".into(), "ambient".into()],
                hold: Duration::from_millis(3000),
            },
            Combo {
                buttons: vec!["ambient".into()],
                hold: Duration::from_millis(10_000),
            },
        ]);
        g.feed(key(ev::KEY_VOICECOMMAND, 1), t);
        g.feed(key(ev::KEY_SCREENSAVER, 1), ms(150));
        // No long press for either button, combo after 3 s from the second press.
        assert!(g.poll(ms(1000)).is_empty());
        assert!(g.poll(ms(3100)).is_empty());
        assert_eq!(g.poll(ms(3150)), vec![Gesture::Combo(0)]);
        assert!(g.poll(ms(4000)).is_empty()); // once per hold
        assert!(g.feed(key(ev::KEY_VOICECOMMAND, 0), ms(4100)).is_empty());
        // Ambient still held: no ordinary long press (it has a combo of its own); the
        // single-button combo fires at 10 s.
        assert!(g.poll(ms(9_000)).is_empty());
        assert_eq!(g.poll(ms(10_200)), vec![Gesture::Combo(1)]);
        assert!(g.feed(key(ev::KEY_SCREENSAVER, 0), ms(10_300)).is_empty());
        assert!(g.poll(ms(12_000)).is_empty());
        // Normal presses work again afterwards.
        g.feed(key(ev::KEY_SCREENSAVER, 1), ms(13_000));
        assert_eq!(
            g.feed(key(ev::KEY_SCREENSAVER, 0), ms(13_050)),
            vec![Gesture::Short("ambient".into())]
        ); // Held past the long time but released before the combo: long press on release.
        g.feed(key(ev::KEY_SCREENSAVER, 1), ms(14_000));
        assert!(g.poll(ms(15_000)).is_empty());
        assert_eq!(
            g.feed(key(ev::KEY_SCREENSAVER, 0), ms(15_100)),
            vec![Gesture::Long("ambient".into())]
        );
    }

    #[test]
    fn a_combo_without_buttons_keeps_its_place() {
        let t = Instant::now();
        let hold = Duration::from_secs(1);
        let combo = |buttons: &[&str]| Combo {
            buttons: buttons.iter().map(|b| b.to_string()).collect(),
            hold,
        };
        let mut g = g().with_combos(vec![combo(&[]), combo(&["action", "ambient"])]);
        assert!(g.poll(t).is_empty());
        g.feed(key(ev::KEY_VOICECOMMAND, 1), t);
        g.feed(key(ev::KEY_SCREENSAVER, 1), t);
        assert_eq!(g.poll(t + hold), vec![Gesture::Combo(1)]); // the index in the settings
    }

    #[test]
    fn consumed_press_and_dropped_events() {
        let t = Instant::now();
        let ms = |m| t + Duration::from_millis(m);
        let mut g = g()
            .with_long("action", Duration::from_millis(1625))
            .with_combos(vec![Combo {
                buttons: vec!["action".into(), "ambient".into()],
                hold: Duration::from_millis(2000),
            }]);
        // A press that silenced a timer: nothing on hold, chord or release.
        g.feed(key(ev::KEY_VOICECOMMAND, 1), t);
        g.consume_held();
        g.feed(key(ev::KEY_SCREENSAVER, 1), ms(100));
        assert!(g.poll(ms(3000)).is_empty());
        assert!(g.feed(key(ev::KEY_SCREENSAVER, 0), ms(3100)).is_empty());
        assert!(g.feed(key(ev::KEY_VOICECOMMAND, 0), ms(3200)).is_empty());
        // A consumed volume key ignores its autorepeat until released.
        g.feed(key(ev::KEY_VOLUMEUP, 1), ms(3300));
        g.consume_held();
        assert!(g.feed(key(ev::KEY_VOLUMEUP, 2), ms(3400)).is_empty());
        g.feed(key(ev::KEY_VOLUMEUP, 0), ms(3500));
        assert_eq!(
            g.feed(key(ev::KEY_VOLUMEUP, 1), ms(3600)),
            vec![Gesture::VolumeSteps(1)]
        );
        g.feed(key(ev::KEY_VOLUMEUP, 0), ms(3700));
        // SYN_DROPPED forgets held buttons: the late release is silent, no stuck long press.
        g.feed(key(ev::KEY_VOICECOMMAND, 1), ms(4000));
        g.feed(
            RawEvent {
                dev: DevKind::Panel,
                ty: ev::EV_SYN,
                code: ev::SYN_DROPPED,
                value: 0,
            },
            ms(4100),
        );
        assert!(g.poll(ms(7000)).is_empty());
        assert!(g.feed(key(ev::KEY_VOICECOMMAND, 0), ms(7100)).is_empty());
    }

    #[test]
    fn mic_switch() {
        let e = RawEvent {
            dev: DevKind::MuteSwitch,
            ty: ev::EV_SW,
            code: ev::SW_MUTE_DEVICE,
            value: 1,
        };
        assert_eq!(g().feed(e, Instant::now()), vec![Gesture::MicMute(true)]);
    }
}
