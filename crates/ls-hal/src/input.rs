//! evdev input. Devices are found by name in `/proc/bus/input/devices` (event numbers are not
//! stable). On Orion:
//!
//! * `aw933xx` — capacitive top panel (buttons + ring slider; KEY 581/582, BTN_TOUCH,
//!   ABS_X, ABS_MT_SLOT/POSITION_X/TRACKING_ID per its capability bitmap);
//! * `mute` — gpio-keys, KEY_MUTE + SW_MUTE_DEVICE (hardware microphone switch);
//! * `vad_keypad` — hardware VAD wakeup, not a button panel;
//! * `input_btrcu` — Bluetooth remote.
//!
//! Exact gesture semantics are unverified; this module only delivers raw events.

use serde::{Deserialize, Serialize};
use std::fs::File;
use std::io::Read;
use std::os::fd::AsRawFd;
use std::path::PathBuf;
use std::sync::mpsc::Sender;

pub const EV_SYN: u16 = 0x00;
pub const SYN_REPORT: u16 = 0;
pub const SYN_DROPPED: u16 = 3;
pub const EV_KEY: u16 = 0x01;
pub const EV_ABS: u16 = 0x03;
pub const EV_SW: u16 = 0x05;

pub const KEY_MUTE: u16 = 113;
pub const KEY_VOLUMEDOWN: u16 = 114;
pub const KEY_VOLUMEUP: u16 = 115;
pub const KEY_SCREENSAVER: u16 = 581;
pub const KEY_VOICECOMMAND: u16 = 582;
pub const BTN_TOUCH: u16 = 330;
pub const SW_MUTE_DEVICE: u16 = 0x0e;
pub const ABS_X: u16 = 0x00;
pub const ABS_MT_SLOT: u16 = 0x2f;
pub const ABS_MT_POSITION_X: u16 = 0x35;
pub const ABS_MT_TRACKING_ID: u16 = 0x39;

/// One raw input event plus the device it came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct RawEvent {
    pub dev: DevKind,
    pub ty: u16,
    pub code: u16,
    pub value: i32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DevKind {
    Panel,
    MuteSwitch,
    Remote,
    Other,
}

impl DevKind {
    pub fn from_name(name: &str) -> DevKind {
        match name {
            "aw933xx" => DevKind::Panel,
            "mute" => DevKind::MuteSwitch,
            "input_btrcu" => DevKind::Remote,
            _ => DevKind::Other,
        }
    }
}

/// `(name, /dev/input/eventN)` pairs parsed from `/proc/bus/input/devices`.
pub fn list_devices(proc_text: &str) -> Vec<(String, PathBuf)> {
    let mut out = Vec::new();
    let mut name = None;
    for line in proc_text.lines() {
        if let Some(n) = line.strip_prefix("N: Name=") {
            name = Some(n.trim_matches('"').to_string());
        } else if let Some(h) = line.strip_prefix("H: Handlers=") {
            if let (Some(n), Some(ev)) = (
                name.take(),
                h.split_whitespace().find(|t| t.starts_with("event")),
            ) {
                out.push((n, PathBuf::from("/dev/input").join(ev)));
            }
        }
    }
    out
}

pub fn find_device(name: &str) -> Option<PathBuf> {
    let text = std::fs::read_to_string("/proc/bus/input/devices").ok()?;
    list_devices(&text)
        .into_iter()
        .find(|(n, _)| n == name)
        .map(|(_, p)| p)
}

/// `struct input_event` size: `timeval` (2 × long) + u16 + u16 + i32.
const EVENT_SIZE: usize = 2 * std::mem::size_of::<libc::c_long>() + 8;

pub fn parse_event(buf: &[u8]) -> (u16, u16, i32) {
    let o = 2 * std::mem::size_of::<libc::c_long>();
    let ty = u16::from_ne_bytes([buf[o], buf[o + 1]]);
    let code = u16::from_ne_bytes([buf[o + 2], buf[o + 3]]);
    let value = i32::from_ne_bytes([buf[o + 4], buf[o + 5], buf[o + 6], buf[o + 7]]);
    (ty, code, value)
}

/// `struct input_absinfo`.
#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct AbsInfo {
    pub value: i32,
    pub minimum: i32,
    pub maximum: i32,
    pub fuzz: i32,
    pub flat: i32,
    pub resolution: i32,
}

/// `EVIOCGABS(axis)` = `_IOR('E', 0x40 + axis, struct input_absinfo)` (Linux generic ioctl
/// encoding as on arm64). Read-only query.
pub fn abs_info(file: &File, axis: u16) -> std::io::Result<AbsInfo> {
    let size = std::mem::size_of::<[i32; 6]>() as libc::c_ulong;
    let req: libc::c_ulong =
        (2 << 30) | (size << 16) | ((b'E' as libc::c_ulong) << 8) | (0x40 + axis as libc::c_ulong);
    let mut v = [0i32; 6];
    // SAFETY: EVIOCGABS writes exactly one input_absinfo (6 × i32) into `v`.
    let r = unsafe { libc::ioctl(file.as_raw_fd(), req as _, v.as_mut_ptr()) };
    if r < 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(AbsInfo {
        value: v[0],
        minimum: v[1],
        maximum: v[2],
        fuzz: v[3],
        flat: v[4],
        resolution: v[5],
    })
}

/// Opens a device read-only and forwards its events until EOF/error. `EV_SYN` is dropped
/// except `SYN_DROPPED` (kernel queue overflow): it is forwarded so the consumer can reset its
/// state, the rest of that packet is skipped, and the microphone switch state is re-read and
/// sent as a synthetic `EV_SW` event.
/// Never grabs the device, so the stock daemon keeps receiving the same events.
pub fn spawn_reader<T: Send + 'static>(
    path: PathBuf,
    dev: DevKind,
    tx: Sender<T>,
    wrap: fn(RawEvent) -> T,
) -> std::io::Result<Option<AbsInfo>> {
    let mut f = File::open(&path)?;
    let abs = if dev == DevKind::Panel {
        abs_info(&f, ABS_X).ok()
    } else {
        None
    };
    std::thread::Builder::new()
        .name(format!("evdev-{}", path.display()))
        .spawn(move || {
            let mut buf = vec![0u8; EVENT_SIZE * 64];
            let mut dropping = false;
            loop {
                match f.read(&mut buf) {
                    Ok(0) => break,
                    Ok(n) => {
                        for chunk in buf[..n].as_chunks::<EVENT_SIZE>().0 {
                            let (ty, code, value) = parse_event(chunk);
                            let mut out = vec![];
                            match (ty, code) {
                                (EV_SYN, SYN_DROPPED) => {
                                    log::warn!(
                                        "evdev {}: events dropped, resetting",
                                        path.display()
                                    );
                                    dropping = true;
                                    out.push(RawEvent {
                                        dev,
                                        ty,
                                        code,
                                        value,
                                    });
                                }
                                (EV_SYN, SYN_REPORT) if dropping => {
                                    dropping = false;
                                    if dev == DevKind::MuteSwitch {
                                        if let Ok(sw) = switch_state(&f) {
                                            out.push(RawEvent {
                                                dev,
                                                ty: EV_SW,
                                                code: SW_MUTE_DEVICE,
                                                value: (sw >> SW_MUTE_DEVICE & 1) as i32,
                                            });
                                        }
                                    }
                                }
                                (EV_SYN, _) => {}
                                _ if dropping => {}
                                _ => out.push(RawEvent {
                                    dev,
                                    ty,
                                    code,
                                    value,
                                }),
                            }
                            for e in out {
                                if tx.send(wrap(e)).is_err() {
                                    return;
                                }
                            }
                        }
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                    Err(e) => {
                        log::error!("evdev {}: {e}", path.display());
                        break;
                    }
                }
            }
        })?;
    Ok(abs)
}

/// Reads the current state of a switch (`EVIOCGSW`) — used for the microphone mute switch at
/// start-up. Returns the bitmap of active switches.
pub fn switch_state(file: &File) -> std::io::Result<u64> {
    let size: libc::c_ulong = 8;
    let req: libc::c_ulong = (2 << 30) | (size << 16) | ((b'E' as libc::c_ulong) << 8) | 0x1b;
    let mut v = 0u64;
    // SAFETY: EVIOCGSW(8) writes up to 8 bytes of switch bitmap into `v`.
    let r = unsafe { libc::ioctl(file.as_raw_fd(), req as _, &mut v as *mut u64) };
    if r < 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(v)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_proc_devices() {
        let text = r#"I: Bus=0019 Vendor=0001 Product=0001 Version=0100
N: Name="mute"
P: Phys=gpio-keys/input0
H: Handlers=event2
B: EV=23

I: Bus=0000 Vendor=0000 Product=0000 Version=0000
N: Name="aw933xx"
H: Handlers=event3
"#;
        let d = list_devices(text);
        assert_eq!(
            d,
            vec![
                ("mute".into(), "/dev/input/event2".into()),
                ("aw933xx".into(), "/dev/input/event3".into())
            ]
        );
    }

    #[test]
    fn parses_event_struct() {
        let mut b = vec![0u8; EVENT_SIZE];
        let o = 2 * std::mem::size_of::<libc::c_long>();
        b[o..o + 2].copy_from_slice(&EV_KEY.to_ne_bytes());
        b[o + 2..o + 4].copy_from_slice(&KEY_VOICECOMMAND.to_ne_bytes());
        b[o + 4..o + 8].copy_from_slice(&1i32.to_ne_bytes());
        assert_eq!(parse_event(&b), (EV_KEY, KEY_VOICECOMMAND, 1));
    }
}
