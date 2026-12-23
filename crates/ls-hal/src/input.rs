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

/// Reopen by name after unplug or overflow. A new descriptor has no stale packets and
/// EVIOCGSW on that same descriptor supplies the initial state before any live events.
pub fn spawn_reader<T: Send + 'static>(
    name: &'static str,
    tx: Sender<T>,
    wrap: fn(RawEvent) -> T,
) -> std::io::Result<()> {
    let dev = DevKind::from_name(name);
    std::thread::Builder::new()
        .name(format!("evdev-{name}"))
        .spawn(move || {
            let send = |ty, code, value| {
                tx.send(wrap(RawEvent {
                    dev,
                    ty,
                    code,
                    value,
                }))
                .is_ok()
            };
            let mut online = true;
            loop {
                let input = find_device(name)
                    .ok_or_else(|| std::io::Error::from(std::io::ErrorKind::NotFound))
                    .and_then(File::open)
                    .and_then(|mut file| {
                        if dev == DevKind::MuteSwitch {
                            let muted = (switch_state(&file)? >> SW_MUTE_DEVICE) & 1;
                            if !send(EV_SW, SW_MUTE_DEVICE, muted as i32) {
                                return Ok(());
                            }
                        }
                        online = true;
                        log::info!("input {name} connected");
                        let mut buf = [0; EVENT_SIZE];
                        loop {
                            file.read_exact(&mut buf)?;
                            let (ty, code, value) = parse_event(&buf);
                            if ty == EV_SYN {
                                if code == SYN_DROPPED {
                                    return Err(std::io::Error::other("events dropped"));
                                }
                            } else if !send(ty, code, value) {
                                return Ok(());
                            }
                        }
                    });
                let Err(e) = input else { return };
                if online {
                    if dev == DevKind::MuteSwitch && !send(EV_SW, SW_MUTE_DEVICE, 1) {
                        return;
                    }
                    if !send(EV_SYN, SYN_DROPPED, 0) {
                        return;
                    }
                    log::warn!("input {name}: {e}, retrying");
                    online = false;
                }
                std::thread::sleep(std::time::Duration::from_secs(1));
            }
        })?;
    Ok(())
}

/// Do not interpret an unsupported switch bit as a confirmed open microphone.
/// EVIOCGBIT verifies that this descriptor advertises SW_MUTE_DEVICE before
/// EVIOCGSW reads its state. Both ioctls return the number of bytes copied.
fn switch_state(file: &File) -> std::io::Result<u64> {
    let bitmap = |code: u8| -> std::io::Result<u64> {
        let req: libc::c_ulong =
            (2 << 30) | (8 << 16) | ((b'E' as libc::c_ulong) << 8) | code as libc::c_ulong;
        let mut bits = 0u64;
        // SAFETY: the evdev query copies at most eight bitmap bytes to bits.
        let n = unsafe { libc::ioctl(file.as_raw_fd(), req as _, &mut bits as *mut u64) };
        if n < 0 {
            return Err(std::io::Error::last_os_error());
        }
        if n <= i32::from(SW_MUTE_DEVICE / 8) {
            return Err(std::io::Error::other("short switch bitmap"));
        }
        Ok(bits)
    };
    if bitmap(0x20 + EV_SW as u8)? & (1 << SW_MUTE_DEVICE) == 0 {
        return Err(std::io::Error::other("mute switch unavailable"));
    }
    bitmap(0x1b)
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
