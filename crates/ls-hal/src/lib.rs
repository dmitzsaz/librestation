//! Hardware abstraction for Yandex Station 3 (Orion).
//!
//! Every device is behind a small trait with a real Linux implementation and a simulator.
//! **Outputs are disabled by default** ([`OutputPolicy`]): a daemon writes to a framebuffer,
//! backlight or mixer only when the corresponding flag is set explicitly in its config. While
//! a flag is off, the output goes to a [`sink::SimSink`] that keeps the last frame for
//! inspection, so the logic can run on the device next to stock Quasar without touching it.
//!
//! Facts marked *unverified* in `docs/hardware.md` are configurable rather than hard-coded.

pub mod alsa;
pub mod backlight;
pub mod frame;
pub mod gfx;
pub mod input;
pub mod ledclip;
pub mod light;
pub mod mixer;
pub mod playback;
pub mod sink;
pub mod wav;

use serde::{Deserialize, Serialize};

/// Which physical outputs a daemon may drive. Everything is `false` unless configured.
#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default, deny_unknown_fields)]
pub struct OutputPolicy {
    /// `/dev/fb1`, the 21×12 front screen.
    pub screen: bool,
    /// `/dev/fb2`, the 36-LED ring.
    pub ring: bool,
    /// Rear ambilight (RGB framebuffer and, on Orion, paired white LEDs).
    pub ambient: bool,
    /// `/sys/class/backlight/fb*/brightness`.
    pub backlight: bool,
    /// ALSA mixer writes (`Master`, ducking controls).
    pub mixer: bool,
    /// Sound through the speakers (assistant answers, earcons).
    pub audio: bool,
}

/// Where a daemon gets its inputs from.
#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum HwMode {
    /// Everything simulated; runs on a development machine.
    #[default]
    Sim,
    /// Real inputs and sensors (read-only); outputs still gated by [`OutputPolicy`].
    Device,
}
