//! Byte sinks for LED framebuffers.

use std::fs::{File, OpenOptions};
use std::io;
use std::os::unix::fs::FileExt;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

pub trait FrameSink: Send {
    fn write(&mut self, bytes: &[u8]) -> io::Result<()>;
    fn describe(&self) -> String;
    /// Whether a successful `write` proves the frame reached the hardware. When not (a
    /// framebuffer without a checked commit), [`Delivery`] re-sends the frame periodically.
    fn verified(&self) -> bool {
        true
    }
}

/// A real `/dev/fbN`. The file is opened on the first write, so constructing it is harmless.
///
/// The Orion LED framebuffer drivers send a frame to the hardware in their `fb_sync` hook,
/// which the generic fbdev `write` calls *before* copying the new bytes: a plain `pwrite`
/// shows the previous frame. Like the stock `maind`, every write is therefore followed by
/// `FBIOPAN_DISPLAY` (zero offset), which syncs the new contents and reports SPI errors
/// (docs/research/orion-screen-driver.md).
pub struct FbSink {
    path: PathBuf,
    file: Option<File>,
    expected_len: usize,
    /// `fb_var_screeninfo` (160 bytes on aarch64) for the pan ioctl, read on open.
    var: [u8; FB_VAR_LEN],
    /// The driver has no pan ioctl: fall back to writing every frame twice (unverified).
    no_pan: bool,
    /// A pan has succeeded on this device: its errors are real delivery errors from then on.
    pan_ok: bool,
    /// Consecutive "unsupported" pan errors before any success.
    pan_unsupported: u32,
}

const FB_VAR_LEN: usize = 160;
const FBIOGET_VSCREENINFO: u64 = 0x4600;
const FBIOPAN_DISPLAY: u64 = 0x4606;
/// `xoffset` and `yoffset` in `fb_var_screeninfo` (after xres, yres, xres_virtual, yres_virtual).
const FB_VAR_OFFSETS: std::ops::Range<usize> = 16..24;

impl FbSink {
    pub fn new(path: impl AsRef<Path>, expected_len: usize) -> Self {
        FbSink {
            path: path.as_ref().to_path_buf(),
            file: None,
            expected_len,
            var: [0; FB_VAR_LEN],
            no_pan: false,
            pan_ok: false,
            pan_unsupported: 0,
        }
    }

    fn open(&mut self) -> io::Result<()> {
        use std::os::fd::AsRawFd;
        let f = OpenOptions::new().read(true).write(true).open(&self.path)?;
        if unsafe {
            libc::ioctl(
                f.as_raw_fd(),
                FBIOGET_VSCREENINFO as _,
                self.var.as_mut_ptr(),
            )
        } < 0
        {
            return Err(io::Error::other(format!(
                "{}: FBIOGET_VSCREENINFO: {}",
                self.path.display(),
                io::Error::last_os_error()
            )));
        }
        self.var[FB_VAR_OFFSETS].fill(0);
        self.file = Some(f);
        Ok(())
    }

    fn write_commit(&mut self, bytes: &[u8]) -> io::Result<()> {
        use std::os::fd::AsRawFd;
        if self.file.is_none() {
            self.open()?;
        }
        let f = self.file.as_ref().unwrap();
        f.write_all_at(bytes, 0)?;
        if self.no_pan {
            // Each write first sends what is in memory, i.e. the frame just written.
            return f.write_all_at(bytes, 0);
        }
        if unsafe { libc::ioctl(f.as_raw_fd(), FBIOPAN_DISPLAY as _, self.var.as_mut_ptr()) } < 0 {
            let e = io::Error::last_os_error();
            // A driver without `fb_pan_display` answers EINVAL every time. Only conclude that
            // after repeated failures and never once a pan has worked (then EINVAL is a real
            // delivery error, e.g. from the SPI send).
            if !matches!(
                e.raw_os_error(),
                Some(libc::EINVAL | libc::ENOTTY | libc::ENOSYS)
            ) {
                self.pan_unsupported = 0; // only consecutive "unsupported" answers count
            } else if !self.pan_ok {
                self.pan_unsupported += 1;
                if self.pan_unsupported >= 3 {
                    log::warn!(
                        "{}: FBIOPAN_DISPLAY unsupported ({e}), writing frames twice",
                        self.path.display()
                    );
                    self.no_pan = true;
                    return f.write_all_at(bytes, 0);
                }
            }
            return Err(io::Error::new(e.kind(), format!("FBIOPAN_DISPLAY: {e}")));
        }
        self.pan_ok = true;
        self.pan_unsupported = 0;
        Ok(())
    }
}

impl FrameSink for FbSink {
    fn write(&mut self, bytes: &[u8]) -> io::Result<()> {
        if bytes.len() != self.expected_len {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!(
                    "{}: frame of {} bytes, expected {}",
                    self.path.display(),
                    bytes.len(),
                    self.expected_len
                ),
            ));
        }
        let r = self.write_commit(bytes);
        if r.is_err() {
            self.file = None;
        }
        r
    }
    fn describe(&self) -> String {
        format!("fb {}", self.path.display())
    }
    fn verified(&self) -> bool {
        !self.no_pan
    }
}

/// Simulator: keeps the last frame (shared, for tests and the `*.debug` API) and optionally
/// mirrors it to a file so a viewer can follow it.
#[derive(Clone, Default)]
pub struct SimSink {
    pub last: Arc<Mutex<Vec<u8>>>,
    pub writes: Arc<Mutex<u64>>,
    mirror: Option<PathBuf>,
    name: String,
}

impl SimSink {
    pub fn new(name: &str, mirror: Option<PathBuf>) -> Self {
        SimSink {
            name: name.to_string(),
            mirror,
            ..Default::default()
        }
    }
    pub fn last(&self) -> Vec<u8> {
        self.last.lock().unwrap().clone()
    }
    pub fn writes(&self) -> u64 {
        *self.writes.lock().unwrap()
    }
}

impl FrameSink for SimSink {
    fn write(&mut self, bytes: &[u8]) -> io::Result<()> {
        *self.last.lock().unwrap() = bytes.to_vec();
        *self.writes.lock().unwrap() += 1;
        if let Some(p) = &self.mirror {
            let tmp = p.with_extension("tmp");
            std::fs::write(&tmp, bytes)?;
            std::fs::rename(&tmp, p)?;
        }
        Ok(())
    }
    fn describe(&self) -> String {
        format!("sim {}", self.name)
    }
}

/// Writes one frame for [`Delivery::deliver`]: errors name the sink, success says whether the
/// delivery is verified.
pub fn write_frame(sink: &mut dyn FrameSink, bytes: &[u8]) -> io::Result<bool> {
    match sink.write(bytes) {
        Ok(()) => Ok(sink.verified()),
        Err(e) => Err(io::Error::new(
            e.kind(),
            format!("{}: {e}", sink.describe()),
        )),
    }
}

/// Picks the real framebuffer only if `allowed`, otherwise a simulator.
pub fn select(
    allowed: bool,
    fb: &Path,
    len: usize,
    sim_name: &str,
    mirror: Option<PathBuf>,
) -> Box<dyn FrameSink> {
    if allowed {
        log::warn!("hardware output enabled: {}", fb.display());
        Box::new(FbSink::new(fb, len))
    } else {
        Box::new(SimSink::new(sim_name, mirror))
    }
}

/// Finds `/dev/fbN` by the framebuffer name in sysfs (`ambilight`, `YNDX LED screen`, `ring`),
/// because numbering is not guaranteed.
pub fn find_fb(name: &str) -> Option<PathBuf> {
    let dir = std::fs::read_dir("/sys/class/graphics").ok()?;
    for e in dir.flatten() {
        let n = std::fs::read_to_string(e.path().join("name")).unwrap_or_default();
        if n.trim() == name {
            return Some(Path::new("/dev").join(e.file_name()));
        }
    }
    None
}

pub const FB_NAME_SCREEN: &str = "YNDX LED screen";
pub const FB_NAME_RING: &str = "ring";
pub const FB_NAME_AMBIENT: &str = "ambilight";

/// What a sink last showed. A frame counts as shown only once its write (and commit)
/// succeeded; after a failure the frame is retried with a growing backoff (0.1 s … 5 s), so a
/// transient error cannot leave a stale frame lit while identical frames are skipped.
pub struct Delivery<T> {
    shown: Option<T>,
    retry_at: Option<std::time::Instant>,
    backoff: std::time::Duration,
    /// Unverified output: write the shown frame again at this time.
    refresh_at: Option<std::time::Instant>,
}

impl<T: PartialEq + Clone> Default for Delivery<T> {
    fn default() -> Self {
        Delivery {
            shown: None,
            retry_at: None,
            backoff: Self::MIN_BACKOFF,
            refresh_at: None,
        }
    }
}

impl<T: PartialEq + Clone> Delivery<T> {
    const MIN_BACKOFF: std::time::Duration = std::time::Duration::from_millis(100);
    const MAX_BACKOFF: std::time::Duration = std::time::Duration::from_secs(5);
    const REFRESH: std::time::Duration = std::time::Duration::from_secs(2);

    /// Whether `frame` should be written now.
    pub fn due(&self, frame: &T, now: std::time::Instant) -> bool {
        let stale = self.shown.as_ref() != Some(frame) || self.refresh_at.is_some_and(|t| now >= t);
        stale && self.retry_at.is_none_or(|t| now >= t)
    }

    /// Writes `frame` through `write` if due; logs the first failure and the recovery. `write`
    /// returns whether delivery is verified (see [`FrameSink::verified`]); unverified frames
    /// are re-sent every 2 s.
    pub fn deliver(
        &mut self,
        frame: &T,
        now: std::time::Instant,
        what: &str,
        write: impl FnOnce() -> io::Result<bool>,
    ) {
        if !self.due(frame, now) {
            return;
        }
        match write() {
            Ok(verified) => {
                if self.retry_at.is_some() {
                    log::info!("{what}: output recovered");
                }
                self.shown = Some(frame.clone());
                self.retry_at = None;
                self.backoff = Self::MIN_BACKOFF;
                self.refresh_at = (!verified).then(|| now + Self::REFRESH);
            }
            Err(e) => {
                if self.retry_at.is_none() {
                    log::error!("{what}: {e} (retrying)");
                } else {
                    log::debug!("{what}: {e}");
                }
                self.shown = None;
                self.retry_at = Some(now + self.backoff);
                self.backoff = (self.backoff * 2).min(Self::MAX_BACKOFF);
            }
        }
    }

    pub fn shown(&self) -> Option<&T> {
        self.shown.as_ref()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{Duration, Instant};

    #[test]
    fn delivery_retries_failed_frames_with_backoff() {
        let t = Instant::now();
        let ms = |m| t + Duration::from_millis(m);
        let mut d = Delivery::<u8>::default();
        let mut calls = 0;
        d.deliver(&1, t, "x", || {
            calls += 1;
            Err(io::Error::other("spi"))
        });
        assert!(!d.due(&1, ms(50)));
        assert_eq!(d.shown(), None);
        assert!(!d.due(&1, ms(50)));
        assert!(d.due(&1, ms(100)));
        d.deliver(&1, ms(100), "x", || Err(io::Error::other("spi")));
        assert!(!d.due(&1, ms(250)));
        d.deliver(&1, ms(300), "x", || {
            calls += 1;
            Ok(true)
        });
        assert_eq!((d.shown(), calls), (Some(&1), 2));
        assert!(!d.due(&1, ms(400)));
        assert!(!d.due(&1, ms(60_000))); // verified: never re-sent
        assert!(d.due(&2, ms(400)));
        // Unverified output is refreshed.
        d.deliver(&2, ms(500), "x", || Ok(false));
        assert!(!d.due(&2, ms(1000)));
        assert!(d.due(&2, ms(2500)));
    }
}
