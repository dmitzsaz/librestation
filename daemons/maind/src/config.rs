use ls_hal::frame::ColorOrder;
use ls_hal::{HwMode, OutputPolicy};
use ls_vqe::framer::ChannelMap;
use ls_vqe::{EngineConfig, OutputKind};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
#[derive(Default)]
pub struct Config {
    pub hardware: Hardware,
    pub volume: VolumeCfg,
    pub buttons: Buttons,
    pub display: DisplayCfg,
    pub brightness: BrightnessCfg,
    pub voice: VoiceCfg,
    pub geo: GeoCfg,
    pub dnd: DndCfg,
    pub timer: TimerCfg,
    pub alarm: AlarmCfg,
}

/// "Do not disturb": all LEDs dark (screen, ring, rear light). On by schedule, by a button
/// chord (`dnd.toggle`) or by the API; a manual choice holds until the next schedule edge.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct DndCfg {
    /// Local-time windows `{"from": "23:00", "to": "08:00"}`; may cross midnight.
    pub schedule: Vec<DndWindow>,
    /// Still show reactions to volume, the mic switch, the assistant and a ringing alarm or timer.
    /// `false` = nothing lights up at all.
    pub feedback: bool,
}

impl Default for DndCfg {
    fn default() -> Self {
        DndCfg {
            schedule: Vec::new(),
            feedback: true,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct DndWindow {
    pub from: String,
    pub to: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct TimerCfg {
    /// Running timers survive restarts.
    pub state_file: Option<String>,
    /// The alarm stops by itself after this long if nobody dismisses it.
    pub ring_seconds: u64,
    pub chime: bool,
}

impl Default for TimerCfg {
    fn default() -> Self {
        TimerCfg {
            state_file: None,
            ring_seconds: 60,
            chime: true,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct AlarmCfg {
    pub state_file: Option<String>,
    pub ring_seconds: u64,
    pub chime: bool,
}

impl Default for AlarmCfg {
    fn default() -> Self {
        Self {
            state_file: None,
            ring_seconds: 120,
            chime: true,
        }
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum TimeFormat {
    #[default]
    #[serde(rename = "24h")]
    H24,
    #[serde(rename = "12h")]
    H12,
}

/// Location and time zone by public IP (`geo.rs`). Off by default (network access).
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct GeoCfg {
    pub enabled: bool,
    /// Optional city override for forecasts. GeoIP continues to refresh.
    pub city: Option<String>,
    /// Tried in order: `ipinfo`, `ip-api`, `ipwho`.
    pub providers: Vec<String>,
    pub refresh_minutes: u64,
    /// Last result, applied at start before the network is up.
    pub cache_file: Option<String>,
}

impl Default for GeoCfg {
    fn default() -> Self {
        GeoCfg {
            enabled: false,
            city: None,
            providers: vec!["ipinfo".into(), "ip-api".into(), "ipwho".into()],
            refresh_minutes: 360,
            cache_file: None,
        }
    }
}

/// Buttons held together (or one button held very long) → action.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ComboCfg {
    pub buttons: Vec<String>,
    pub hold_ms: u64,
    pub action: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct Hardware {
    pub mode: HwMode,
    pub outputs: OutputPolicy,
    pub ring_order: ColorOrder,
    /// Mirror simulated frames into this directory (`screen.bin`, `ring.bin`) for viewers.
    pub sim_mirror_dir: Option<String>,
    pub alsa_card: u32,
    pub playback: String,
    /// Clear the enabled screen and ring outputs at boot.
    pub blank_on_start: bool,
}

impl Default for Hardware {
    fn default() -> Self {
        Hardware {
            mode: HwMode::Sim,
            outputs: OutputPolicy::default(),
            ring_order: ColorOrder::Bgr,
            sim_mirror_dir: None,
            alsa_card: 0,
            playback: "alsa:default".into(),
            blank_on_start: false,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct VolumeCfg {
    /// Percent → `Master Playback Volume` raw points, linearly interpolated. Default derived
    /// from stock `volume_manager_settings.platformToAlsaMap` (platform 0..1000 → 0..255).
    pub curve: Vec<(u8, i64)>,
    pub step: u8,
    /// Volume per touch-ring position, in 1/1000 of full scale (stock `touch_handler`
    /// `volume_change_coefficient` = 25: 2.5 % per position, 50 % per turn).
    pub ring_permille_per_position: i32,
    /// Overlay duration after a change.
    pub overlay_ms: u64,
    pub max_level: u8,
    /// Where the user's level is kept across restarts (`None` = not persisted).
    pub state_file: Option<String>,
    /// Applied at start when nothing is saved. `hardvold` leaves `Master` at 255 after boot.
    pub startup_level: u8,
    /// A saved level above this is lowered at start, so a reboot is never loud.
    pub startup_max: u8,
}

impl Default for VolumeCfg {
    fn default() -> Self {
        VolumeCfg {
            curve: vec![
                (0, 0),
                (10, 14),
                (30, 102),
                (50, 163),
                (90, 240),
                (100, 255),
            ],
            // Stock steps are tens (the stock volume animation settles on 0, 10 … 100).
            step: 10,
            ring_permille_per_position: 25,
            overlay_ms: 1500,
            max_level: 100,
            state_file: None,
            startup_level: 10,
            startup_max: 50,
        }
    }
}

/// Button action names: `media.play_pause`, `media.next`, `media.previous`, `media.stop`,
/// `assistant.activate`, `assistant.cancel`, `ambient.toggle`, `volume.up`, `volume.down`,
/// `dnd.toggle`, `dnd.on`, `dnd.off`, `timer.dismiss`, `timer.cancel`, `setup.toggle` (event
/// for the setup/onboarding service), `none`.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct Buttons {
    pub action_short: String,
    pub action_long: String,
    pub action_double: String,
    pub ambient_short: String,
    pub ambient_long: String,
    /// Microphone button (`KEY_MUTE`; the switch state itself comes as `SW_MUTE_DEVICE`).
    pub mute_short: String,
    pub mute_long: String,
    pub long_press_ms: u64,
    /// Stock: the Alice hold fires ~325 + 1300 ms after the press.
    pub action_long_ms: u64,
    /// Stock: holding the microphone button > 5 s requests setup mode.
    pub mute_long_ms: u64,
    pub double_press_ms: u64,
    /// evdev key code → logical button; overrides the defaults (`docs/hardware.md`).
    pub keymap: BTreeMap<u16, String>,
    /// Chords; the buttons of a chord do not produce their own gestures. Default: centre +
    /// ambient for 2 s toggles "do not disturb".
    pub combos: Vec<ComboCfg>,
}

impl Default for Buttons {
    fn default() -> Self {
        let mut keymap = BTreeMap::new();
        keymap.insert(ls_hal::input::KEY_VOICECOMMAND, "action".into());
        keymap.insert(ls_hal::input::KEY_SCREENSAVER, "ambient".into());
        keymap.insert(ls_hal::input::KEY_VOLUMEUP, "volume_up".into());
        keymap.insert(ls_hal::input::KEY_VOLUMEDOWN, "volume_down".into());
        Buttons {
            action_short: "media.play_pause".into(),
            action_long: "assistant.activate".into(),
            // The stock firmware has no double press (it would delay every short press).
            action_double: "none".into(),
            ambient_short: "ambient.toggle".into(),
            ambient_long: "ambient.next_effect".into(),
            mute_short: "none".into(),
            mute_long: "setup.toggle".into(),
            long_press_ms: 1000,
            action_long_ms: 1625,
            mute_long_ms: 5000,
            double_press_ms: 350,
            keymap,
            combos: vec![ComboCfg {
                buttons: vec!["action".into(), "ambient".into()],
                hold_ms: 2000,
                action: "dnd.toggle".into(),
            }],
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct DisplayCfg {
    pub clock: bool,
    pub blink_colon: bool,
    /// Fixed UTC offset; `None` = system local time (`TZ` / `/etc/localtime`).
    pub utc_offset_minutes: Option<i32>,
    /// `24h` or `12h` (stock 12 h: 12, 01…11, no AM/PM).
    pub time_format: TimeFormat,
    /// Manual time zone: IANA name (`Europe/Moscow`) or POSIX rule (`MSK-3`). Overrides `geo`.
    pub tz: Option<String>,
    /// Stock clips (`volume.led`, `sound_mute.led`, `mute.led`, `unmute.led`), e.g.
    /// `/system/vendor/quasar/ledpatterns/screen`; `None` = built-in overlays.
    pub animations_dir: Option<String>,
    /// Music visualization when no preference has been saved. Auto cycles on track changes.
    pub music_ring: crate::music::Style,
    /// Persist explicit ring.music choices across restarts. None keeps them in memory only.
    pub music_ring_state_file: Option<String>,
    /// Longest lease an application may take without renewing.
    pub max_lease_ms: u64,
    /// Gamma applied to screen pixels on output (stock `leds.screen.colorCorrection.gamma`).
    pub gamma: f32,
    /// Stock fade-in of the clock after another screen.
    pub clock_fade: bool,
}

impl Default for DisplayCfg {
    fn default() -> Self {
        DisplayCfg {
            clock: true,
            blink_colon: false,
            time_format: TimeFormat::H24,
            utc_offset_minutes: None,
            tz: None,
            animations_dir: None,
            music_ring: Default::default(),
            music_ring_state_file: None,
            max_lease_ms: 60_000,
            gamma: 2.2,
            clock_fade: true,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct BrightnessCfg {
    pub auto: bool,
    pub manual_level: u8,
    /// Sensor reading → backlight level, interpolated on log10(lux + 1).
    pub curve: Vec<(f32, u8)>,
    pub min_level: u8,
    pub smoothing_s: f32,
    /// Backlight devices driven (`fb1` screen, `fb2` ring).
    pub devices: Vec<String>,
}

impl Default for BrightnessCfg {
    fn default() -> Self {
        BrightnessCfg {
            auto: true,
            manual_level: 128,
            curve: vec![(0.0, 6), (5.0, 24), (50.0, 90), (300.0, 200), (1000.0, 255)],
            min_level: 4,
            smoothing_s: 3.0,
            devices: vec!["fb1".into(), "fb2".into()],
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct VoiceCfg {
    pub enabled: bool,
    /// Allow local acoustic measurements while a music output requests them.
    pub room_analysis: bool,
    pub wake_word: ls_ipc::voice::WakeWord,
    /// `alsa:<pcm>` (e.g. `alsa:default`), `file:<path.wav>` (looped, real-time paced) or `silence`.
    pub source: String,
    pub engine: EngineConfig,
    pub map: ChannelMap,
    pub output: OutputKind,
    /// Linear gain applied before conversion to S16.
    pub gain: f32,
    pub history_seconds: u32,
    /// The engine gets `round(volume% * speaker_level_max / 100)` as its speaker level. Stock
    /// Orion passes 500 at 50% volume.
    pub speaker_level_max: i32,
}

impl Default for VoiceCfg {
    fn default() -> Self {
        VoiceCfg {
            enabled: false,
            room_analysis: false,
            wake_word: Default::default(),
            source: "silence".into(),
            engine: EngineConfig::default(),
            map: ChannelMap::default(),
            output: OutputKind::Omni,
            gain: 1.0,
            history_seconds: 10,
            speaker_level_max: 1000,
        }
    }
}

pub fn load(path: Option<&str>) -> Result<Config, String> {
    match path {
        None => Ok(Config::default()),
        Some(p) => {
            let text = std::fs::read_to_string(p).map_err(|e| format!("{p}: {e}"))?;
            serde_json::from_str(&text).map_err(|e| format!("{p}: {e}"))
        }
    }
}
