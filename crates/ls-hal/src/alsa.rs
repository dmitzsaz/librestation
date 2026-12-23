//! Minimal ALSA PCM access through `dlopen("libasound.so.2")`.
//!
//! `snd_pcm_set_params` avoids the `snd_pcm_hw_params_*` symbol-versioning trap described for some
//! Yandex firmwares. Nothing is opened until [`Pcm::open`] is called, and the daemons call it
//! only when capture/playback is enabled in their config.
//!
//! Orion capture topology (from `/etc/asound.conf`): `default` capture = `mroute` = 13 channels
//! at 96 kHz built by `type multi` from `hw:0,3` LOOPBACK (14 ch; channels 0,2,3,4,5,6,8,9,11,12,13)
//! and `ultrasound` capture (`hw:0,0`, 2 ch). `hw:0,3` and `hw:0,0` capture are exclusive and
//! currently held by stock `maind --platformd`.

use libloading::Library;
use std::ffi::{c_char, c_int, c_long, c_uint, c_void, CStr, CString};
use std::marker::PhantomData;
use std::sync::OnceLock;

type PcmPtr = *mut c_void;

struct Api {
    open: unsafe extern "C" fn(*mut PcmPtr, *const c_char, c_int, c_int) -> c_int,
    set_params: unsafe extern "C" fn(PcmPtr, c_int, c_int, c_uint, c_uint, c_int, c_uint) -> c_int,
    readi: unsafe extern "C" fn(PcmPtr, *mut c_void, c_ulong_t) -> c_long,
    writei: unsafe extern "C" fn(PcmPtr, *const c_void, c_ulong_t) -> c_long,
    recover: unsafe extern "C" fn(PcmPtr, c_int, c_int) -> c_int,
    close: unsafe extern "C" fn(PcmPtr) -> c_int,
    drain: unsafe extern "C" fn(PcmPtr) -> c_int,
    delay: Option<unsafe extern "C" fn(PcmPtr, *mut c_long) -> c_int>,
    strerror: unsafe extern "C" fn(c_int) -> *const c_char,
}

#[allow(non_camel_case_types)]
type c_ulong_t = std::ffi::c_ulong;

const SND_PCM_STREAM_PLAYBACK: c_int = 0;
const SND_PCM_STREAM_CAPTURE: c_int = 1;
const SND_PCM_FORMAT_S16_LE: c_int = 2;
const SND_PCM_FORMAT_S32_LE: c_int = 10;
const SND_PCM_ACCESS_RW_INTERLEAVED: c_int = 3;

fn api() -> Result<&'static Api, String> {
    static API: OnceLock<Result<Api, String>> = OnceLock::new();
    API.get_or_init(|| {
        // SAFETY: libasound has no initialisation preconditions; it is never unloaded.
        let lib = unsafe { Library::new("libasound.so.2") }.map_err(|e| e.to_string())?;
        // SAFETY: the prototypes below are the documented alsa-lib C API.
        let api = unsafe {
            Api {
                open: *lib.get(b"snd_pcm_open\0").map_err(|e| e.to_string())?,
                set_params: *lib
                    .get(b"snd_pcm_set_params\0")
                    .map_err(|e| e.to_string())?,
                readi: *lib.get(b"snd_pcm_readi\0").map_err(|e| e.to_string())?,
                writei: *lib.get(b"snd_pcm_writei\0").map_err(|e| e.to_string())?,
                recover: *lib.get(b"snd_pcm_recover\0").map_err(|e| e.to_string())?,
                close: *lib.get(b"snd_pcm_close\0").map_err(|e| e.to_string())?,
                delay: lib.get(b"snd_pcm_delay\0").ok().map(|symbol| *symbol),
                drain: *lib.get(b"snd_pcm_drain\0").map_err(|e| e.to_string())?,
                strerror: *lib.get(b"snd_strerror\0").map_err(|e| e.to_string())?,
            }
        };
        std::mem::forget(lib);
        Ok(api)
    })
    .as_ref()
    .map_err(Clone::clone)
}

fn err(api: &Api, what: &str, code: c_int) -> String {
    // SAFETY: snd_strerror returns a static string.
    let msg = unsafe { CStr::from_ptr((api.strerror)(code)) }.to_string_lossy();
    format!("{what}: {msg} ({code})")
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Direction {
    Capture,
    Playback,
}

/// Interleaved PCM. The constructor fixes the ALSA format and sample type together.
pub struct Pcm<T = i16> {
    sample: PhantomData<T>,
    api: &'static Api,
    pcm: PcmPtr,
    channels: u32,
    pub rate: u32,
}

// SAFETY: a PCM handle is used from one thread at a time (methods take &mut self).
unsafe impl<T: Send> Send for Pcm<T> {}

impl Pcm {
    pub fn open(
        name: &str,
        dir: Direction,
        channels: u32,
        rate: u32,
        latency_us: u32,
    ) -> Result<Pcm, String> {
        Self::open_interleaved(name, dir, channels, rate, latency_us, SND_PCM_FORMAT_S16_LE)
    }

    /// Reads up to `buf.len() / channels` frames; recovers from overruns (returns 0 then).
    pub fn read(&mut self, buf: &mut [i16]) -> Result<usize, String> {
        let frames = (buf.len() / self.channels as usize) as c_ulong_t;
        // SAFETY: buffer holds `frames * channels` samples.
        let n = unsafe { (self.api.readi)(self.pcm, buf.as_mut_ptr().cast(), frames) };
        if n < 0 {
            // SAFETY: valid handle.
            let r = unsafe { (self.api.recover)(self.pcm, n as c_int, 1) };
            if r < 0 {
                return Err(err(self.api, "snd_pcm_readi", n as c_int));
            }
            log::warn!("alsa capture overrun recovered");
            return Ok(0);
        }
        Ok(n as usize)
    }
}

impl Pcm<i32> {
    /// Full-scale signed PCM. ALSA plug aligns the high 24 bits for an S24_LE slave.
    pub fn open_playback_i32(
        name: &str,
        channels: u32,
        rate: u32,
        latency_us: u32,
    ) -> Result<Self, String> {
        Self::open_interleaved(
            name,
            Direction::Playback,
            channels,
            rate,
            latency_us,
            SND_PCM_FORMAT_S32_LE,
        )
    }
}

impl<T> Pcm<T> {
    pub fn channels(&self) -> u32 {
        self.channels
    }

    fn open_interleaved(
        name: &str,
        dir: Direction,
        channels: u32,
        rate: u32,
        latency_us: u32,
        format: c_int,
    ) -> Result<Self, String> {
        if channels == 0 {
            return Err("ALSA needs at least one channel".into());
        }
        let api = api()?;
        let cname = CString::new(name).map_err(|e| e.to_string())?;
        let mut pcm: PcmPtr = std::ptr::null_mut();
        let stream = match dir {
            Direction::Capture => SND_PCM_STREAM_CAPTURE,
            Direction::Playback => SND_PCM_STREAM_PLAYBACK,
        };
        // SAFETY: out-pointer to a local, NUL-terminated name.
        let r = unsafe { (api.open)(&mut pcm, cname.as_ptr(), stream, 0) };
        if r < 0 {
            return Err(err(api, &format!("snd_pcm_open {name}"), r));
        }
        // SAFETY: valid handle.
        let r = unsafe {
            (api.set_params)(
                pcm,
                format,
                SND_PCM_ACCESS_RW_INTERLEAVED,
                channels,
                rate,
                // Orion mixes at 48 kHz. Let the playback plug convert music
                // at its native rate, while capture must match VQE exactly.
                c_int::from(dir == Direction::Playback),
                latency_us,
            )
        };
        if r < 0 {
            // SAFETY: valid handle, closed once.
            unsafe { (api.close)(pcm) };
            return Err(err(
                api,
                &format!("snd_pcm_set_params {name} {channels}ch {rate}Hz"),
                r,
            ));
        }
        Ok(Pcm {
            sample: PhantomData,
            api,
            pcm,
            channels,
            rate,
        })
    }

    pub fn write(&mut self, buf: &[T]) -> Result<usize, String> {
        let frames = (buf.len() / self.channels as usize) as c_ulong_t;
        // SAFETY: buffer holds `frames * channels` samples.
        let n = unsafe { (self.api.writei)(self.pcm, buf.as_ptr().cast(), frames) };
        if n < 0 {
            // SAFETY: valid handle.
            let r = unsafe { (self.api.recover)(self.pcm, n as c_int, 1) };
            if r < 0 {
                return Err(err(self.api, "snd_pcm_writei", n as c_int));
            }
            return Ok(0);
        }
        Ok(n as usize)
    }

    /// Frames ahead of the DAC in this PCM's sample rate. Some plug-ins lack a clock.
    pub fn playback_delay(&mut self) -> Option<u64> {
        let delay = self.api.delay?;
        let mut frames = 0;
        // SAFETY: valid PCM and a writable snd_pcm_sframes_t (signed long).
        let rc = unsafe { delay(self.pcm, &mut frames) };
        (rc >= 0).then_some(frames.max(0) as u64)
    }

    pub fn drain(&mut self) -> Result<(), String> {
        // SAFETY: valid handle.
        let rc = unsafe { (self.api.drain)(self.pcm) };
        if rc < 0 {
            return Err(err(self.api, "snd_pcm_drain", rc));
        }
        Ok(())
    }
}

impl<T> Drop for Pcm<T> {
    fn drop(&mut self) {
        // SAFETY: valid handle, closed once.
        unsafe { (self.api.close)(self.pcm) };
    }
}

/// Removes the SysV IPC state of a dmix (`ipc_key`) that nobody is attached to any more, so the
/// next client starts from scratch. Returns whether anything was removed.
///
/// dmix keeps its state in shared memory `ipc_key` (and `ipc_key + 1`) plus a semaphore
/// `ipc_key`, and only its last client removes them, on close. A client that dies with the PCM
/// open (killed, crashed) leaves them behind with no one attached; the next client attaches to
/// that dead state, the slave never starts and every write blocks: silence, no error. Segments
/// with attached clients (anyone playing) are never touched.
#[cfg(target_os = "linux")]
pub fn clear_stale_dmix(ipc_key: i32) -> bool {
    // SAFETY: plain SysV IPC calls on ids the kernel hands back; the stat buffer is local.
    unsafe {
        let mut stale = Vec::new();
        for key in [ipc_key, ipc_key + 1] {
            let id = libc::shmget(key, 0, 0);
            if id < 0 {
                continue; // absent
            }
            let mut ds: libc::shmid_ds = std::mem::zeroed();
            if libc::shmctl(id, libc::IPC_STAT, &mut ds) < 0 || ds.shm_nattch != 0 {
                return false; // in use (or unreadable): leave it all alone
            }
            stale.push(id);
        }
        if stale.is_empty() {
            return false; // no segment: a semaphore alone may be a client opening right now
        }
        for id in stale {
            libc::shmctl(id, libc::IPC_RMID, std::ptr::null_mut());
        }
        let sem = libc::semget(ipc_key, 0, 0);
        if sem >= 0 {
            libc::semctl(sem, 0, libc::IPC_RMID);
        }
        true
    }
}

#[cfg(not(target_os = "linux"))]
pub fn clear_stale_dmix(_ipc_key: i32) -> bool {
    false
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::clear_stale_dmix;

    /// Builds a dmix-like set (shm key, key + 1, semaphore key) on a private test key.
    unsafe fn make(key: i32) -> [i32; 2] {
        let a = libc::shmget(key, 4096, libc::IPC_CREAT | 0o600);
        let b = libc::shmget(key + 1, 4096, libc::IPC_CREAT | 0o600);
        assert!(libc::semget(key, 1, libc::IPC_CREAT | 0o600) >= 0);
        assert!(a >= 0 && b >= 0);
        [a, b]
    }

    #[test]
    fn removes_only_abandoned_dmix_state() {
        let key = 0x6c73_0000 + (std::process::id() as i32 & 0xfff) * 2;
        unsafe {
            // Someone attached: left alone.
            let [a, b] = make(key);
            let p = libc::shmat(a, std::ptr::null(), 0);
            assert!(!clear_stale_dmix(key));
            assert!(libc::shmget(key, 0, 0) >= 0);
            libc::shmdt(p);
            // Abandoned (nattch 0): segments and semaphore removed.
            assert!(clear_stale_dmix(key));
            assert!(libc::shmget(key, 0, 0) < 0);
            assert!(libc::shmget(key + 1, 0, 0) < 0);
            assert!(libc::semget(key, 0, 0) < 0);
            let _ = b;
            // Nothing there: nothing to do.
            assert!(!clear_stale_dmix(key));
        }
    }
}
