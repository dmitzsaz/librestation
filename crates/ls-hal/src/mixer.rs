//! ALSA mixer controls.
//!
//! On Orion `Master Playback Volume` (0..255) is a user control created by `hardvold`, which
//! maps it onto the ACM8625 amplifiers (`/etc/hardvold.config`). Writing `Master` is therefore
//! enough to change the global volume. Stream-level ducking uses `softvol` controls that our
//! own `asound.conf` adds in front of `speakers`.
//!
//! The first implementation shells out to BusyBox-independent `amixer` (present in the
//! firmware); it keeps libasound out of the daemon until the ctl ABI is wired up.

use std::collections::HashMap;
use std::process::Command;
use std::sync::{Arc, Mutex};

pub trait Mixer: Send {
    fn get(&mut self, control: &str) -> std::io::Result<Vec<i64>>;
    /// Sets every channel of `control` to `value`.
    fn set(&mut self, control: &str, value: i64) -> std::io::Result<()>;
}

pub const MASTER: &str = "Master Playback Volume";

pub struct AmixerCli {
    card: u32,
}

impl AmixerCli {
    pub fn new(card: u32) -> Self {
        AmixerCli { card }
    }
}

/// Parses `  : values=14` or `  : values=225,225` from `amixer cget`.
pub fn parse_cget(out: &str) -> Option<Vec<i64>> {
    let line = out
        .lines()
        .find(|l| l.trim_start().starts_with(": values="))?;
    let vals = line.trim_start().trim_start_matches(": values=");
    vals.split(',').map(|v| v.trim().parse().ok()).collect()
}

impl Mixer for AmixerCli {
    fn get(&mut self, control: &str) -> std::io::Result<Vec<i64>> {
        let out = Command::new("amixer")
            .args([
                "-c",
                &self.card.to_string(),
                "cget",
                &format!("name={control}"),
            ])
            .output()?;
        let s = String::from_utf8_lossy(&out.stdout);
        parse_cget(&s).ok_or_else(|| std::io::Error::other(format!("amixer cget {control}: {s}")))
    }
    fn set(&mut self, control: &str, value: i64) -> std::io::Result<()> {
        let st = Command::new("amixer")
            .args([
                "-q",
                "-c",
                &self.card.to_string(),
                "cset",
                &format!("name={control}"),
                &value.to_string(),
            ])
            .status()?;
        if st.success() {
            Ok(())
        } else {
            Err(std::io::Error::other(format!(
                "amixer cset {control} {value}: {st}"
            )))
        }
    }
}

/// Direct kernel control access (`SNDRV_CTL_IOCTL_ELEM_READ/WRITE` on `/dev/snd/controlC<n>`):
/// no process per change, so the touch ring can drive the volume smoothly. Controls are
/// addressed by mixer name.
pub struct CtlMixer {
    f: std::fs::File,
}

/// `struct snd_ctl_elem_id`.
#[repr(C)]
#[derive(Clone, Copy)]
struct ElemId {
    numid: u32,
    iface: i32,
    device: u32,
    subdevice: u32,
    name: [u8; 44],
    index: u32,
}

/// `struct snd_ctl_elem_value` on 64-bit (1224 bytes): id, `indirect` bit-field word, the
/// value union (`long[128]`), `reserved[128]`.
#[repr(C)]
struct ElemValue {
    id: ElemId,
    indirect: u32,
    _pad: u32,
    value: [i64; 128],
    reserved: [u8; 128],
}

const _: () = assert!(std::mem::size_of::<ElemValue>() == 1224);
const IFACE_MIXER: i32 = 2;
const fn ctl_iowr(nr: u64, size: usize) -> u64 {
    (3 << 30) | ((size as u64) << 16) | ((b'U' as u64) << 8) | nr
}
const ELEM_READ: u64 = ctl_iowr(0x12, std::mem::size_of::<ElemValue>());
const ELEM_WRITE: u64 = ctl_iowr(0x13, std::mem::size_of::<ElemValue>());

impl CtlMixer {
    pub fn open(card: u32) -> std::io::Result<Self> {
        let f = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(format!("/dev/snd/controlC{card}"))?;
        Ok(CtlMixer { f })
    }

    fn value(control: &str) -> std::io::Result<Box<ElemValue>> {
        let mut id = ElemId {
            numid: 0,
            iface: IFACE_MIXER,
            device: 0,
            subdevice: 0,
            name: [0; 44],
            index: 0,
        };
        let n = control.as_bytes();
        if n.len() >= id.name.len() {
            return Err(std::io::Error::other(format!(
                "control name too long: {control}"
            )));
        }
        id.name[..n.len()].copy_from_slice(n);
        Ok(Box::new(ElemValue {
            id,
            indirect: 0,
            _pad: 0,
            value: [0; 128],
            reserved: [0; 128],
        }))
    }

    fn ioctl(&self, req: u64, v: &mut ElemValue) -> std::io::Result<()> {
        use std::os::fd::AsRawFd;
        // SAFETY: `v` is a correctly sized `snd_ctl_elem_value` the kernel reads/writes.
        if unsafe { libc::ioctl(self.f.as_raw_fd(), req as _, v as *mut ElemValue) } < 0 {
            return Err(std::io::Error::last_os_error());
        }
        Ok(())
    }
}

impl Mixer for CtlMixer {
    fn get(&mut self, control: &str) -> std::io::Result<Vec<i64>> {
        let mut v = Self::value(control)?;
        self.ioctl(ELEM_READ, &mut v)
            .map_err(|e| std::io::Error::new(e.kind(), format!("read {control}: {e}")))?;
        Ok(vec![v.value[0]])
    }
    fn set(&mut self, control: &str, value: i64) -> std::io::Result<()> {
        let mut v = Self::value(control)?;
        // Read first so channels beyond the first keep the same layout, then set them all
        // (stereo softvol controls have two; extra entries are ignored by the kernel).
        self.ioctl(ELEM_READ, &mut v)
            .map_err(|e| std::io::Error::new(e.kind(), format!("read {control}: {e}")))?;
        v.value[..2].fill(value);
        self.ioctl(ELEM_WRITE, &mut v)
            .map_err(|e| std::io::Error::new(e.kind(), format!("write {control}: {e}")))
    }
}

/// `struct snd_ctl_event` (72 bytes): `int type`, then for `SNDRV_CTL_EVENT_ELEM` a value mask
/// and `struct snd_ctl_elem_id` (numid, iface, device, subdevice, name[44], index).
const CTL_EVENT_SIZE: usize = 72;
const CTL_EVENT_ELEM: i32 = 0;
const CTL_EVENT_MASK_VALUE: u32 = 1;

/// Name of the control whose value changed, from one raw `snd_ctl_event`.
pub fn parse_ctl_event(b: &[u8]) -> Option<String> {
    if b.len() < CTL_EVENT_SIZE || i32::from_ne_bytes(b[0..4].try_into().ok()?) != CTL_EVENT_ELEM {
        return None;
    }
    let mask = u32::from_ne_bytes(b[4..8].try_into().ok()?);
    if mask == u32::MAX || mask & CTL_EVENT_MASK_VALUE == 0 {
        return None; // element removed, or not a value change
    }
    let name = &b[24..68];
    let end = name.iter().position(|&c| c == 0).unwrap_or(name.len());
    Some(String::from_utf8_lossy(&name[..end]).into_owned())
}

/// Watches `/dev/snd/controlC<card>` (kernel ctl events, no polling) and sends `wrap()` each
/// time the value of `control` changes — whoever changed it, including ourselves.
pub fn spawn_ctl_watch<T: Send + 'static>(
    card: u32,
    control: &'static str,
    tx: std::sync::mpsc::Sender<T>,
    wrap: fn() -> T,
) -> std::io::Result<()> {
    use std::io::Read;
    use std::os::fd::AsRawFd;
    let path = format!("/dev/snd/controlC{card}");
    let mut f = std::fs::File::open(&path)?;
    // SNDRV_CTL_IOCTL_SUBSCRIBE_EVENTS = _IOWR('U', 0x16, int)
    let req: libc::c_ulong = (3 << 30) | (4 << 16) | ((b'U' as libc::c_ulong) << 8) | 0x16;
    let mut on: libc::c_int = 1;
    // SAFETY: the ioctl reads/writes one int.
    if unsafe { libc::ioctl(f.as_raw_fd(), req as _, &mut on as *mut libc::c_int) } < 0 {
        return Err(std::io::Error::last_os_error());
    }
    std::thread::Builder::new()
        .name("alsa-ctl".into())
        .spawn(move || {
            let mut buf = [0u8; CTL_EVENT_SIZE * 16];
            loop {
                match f.read(&mut buf) {
                    Ok(0) => break,
                    Ok(n) => {
                        let hit = buf[..n]
                            .as_chunks::<CTL_EVENT_SIZE>()
                            .0
                            .iter()
                            .filter_map(|e| parse_ctl_event(e))
                            .any(|name| name == control);
                        if hit && tx.send(wrap()).is_err() {
                            break;
                        }
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                    Err(e) => {
                        log::error!("{path}: {e}");
                        break;
                    }
                }
            }
        })?;
    Ok(())
}

/// Simulator; every write is recorded.
#[derive(Clone, Default)]
pub struct SimMixer {
    pub values: Arc<Mutex<HashMap<String, i64>>>,
    pub log: Arc<Mutex<Vec<(String, i64)>>>,
    /// Makes writes fail (tests).
    pub fail: Arc<std::sync::atomic::AtomicBool>,
}

impl SimMixer {
    pub fn with(control: &str, v: i64) -> Self {
        let m = SimMixer::default();
        m.values.lock().unwrap().insert(control.into(), v);
        m
    }
}

impl Mixer for SimMixer {
    fn get(&mut self, control: &str) -> std::io::Result<Vec<i64>> {
        Ok(vec![*self
            .values
            .lock()
            .unwrap()
            .get(control)
            .unwrap_or(&0)])
    }
    fn set(&mut self, control: &str, value: i64) -> std::io::Result<()> {
        if self.fail.load(std::sync::atomic::Ordering::SeqCst) {
            return Err(std::io::Error::other("simulated mixer failure"));
        }
        self.values.lock().unwrap().insert(control.into(), value);
        self.log.lock().unwrap().push((control.into(), value));
        Ok(())
    }
}

/// Read-only wrapper used when mixer writes are not allowed: reads go to the device, writes
/// are logged and kept locally so the daemon logic still runs.
pub struct ReadOnlyMixer<M: Mixer> {
    inner: M,
    shadow: HashMap<String, i64>,
}

impl<M: Mixer> ReadOnlyMixer<M> {
    pub fn new(inner: M) -> Self {
        ReadOnlyMixer {
            inner,
            shadow: HashMap::new(),
        }
    }
}

impl<M: Mixer> Mixer for ReadOnlyMixer<M> {
    fn get(&mut self, control: &str) -> std::io::Result<Vec<i64>> {
        if let Some(v) = self.shadow.get(control) {
            return Ok(vec![*v]);
        }
        self.inner.get(control)
    }
    fn set(&mut self, control: &str, value: i64) -> std::io::Result<()> {
        log::info!("mixer (read-only): would set {control} = {value}");
        self.shadow.insert(control.into(), value);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_ctl_event() {
        let mut b = [0u8; CTL_EVENT_SIZE];
        b[4..8].copy_from_slice(&1u32.to_ne_bytes());
        b[24..24 + MASTER.len()].copy_from_slice(MASTER.as_bytes());
        assert_eq!(parse_ctl_event(&b).as_deref(), Some(MASTER));
        b[4..8].copy_from_slice(&4u32.to_ne_bytes()); // info change only
        assert_eq!(parse_ctl_event(&b), None);
    }

    #[test]
    fn parses_amixer_output() {
        let s = "numid=53,iface=MIXER,name='Master Playback Volume'\n  ; type=INTEGER,access=rw----W-,values=1,min=0,max=255,step=0\n  : values=14\n";
        assert_eq!(parse_cget(s), Some(vec![14]));
        assert_eq!(parse_cget("  : values=225,225\n"), Some(vec![225, 225]));
    }
}
