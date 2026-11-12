//! Minimal ALSA PCM access through `dlopen("libasound.so.2")`.
//!
//! Only `snd_pcm_open` / `snd_pcm_set_params` / `readi` / `writei` / `recover` are used:
//! `set_params` avoids the `snd_pcm_hw_params_*` symbol-versioning trap described for some
//! Yandex firmwares. Nothing is opened until [`Pcm::open`] is called, and the daemons call it
//! only when capture/playback is enabled in their config.
//!
//! Orion capture topology (from `/etc/asound.conf`): `default` capture = `mroute` = 13 channels
//! at 96 kHz built by `type multi` from `hw:0,3` LOOPBACK (14 ch; channels 0,2,3,4,5,6,8,9,11,12,13)
//! and `ultrasound` capture (`hw:0,0`, 2 ch). `hw:0,3` and `hw:0,0` capture are exclusive and
//! currently held by stock `maind --platformd`.

use libloading::Library;
use std::ffi::{c_char, c_int, c_long, c_uint, c_void, CStr, CString};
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
    strerror: unsafe extern "C" fn(c_int) -> *const c_char,
}

#[allow(non_camel_case_types)]
type c_ulong_t = std::ffi::c_ulong;

const SND_PCM_STREAM_PLAYBACK: c_int = 0;
const SND_PCM_STREAM_CAPTURE: c_int = 1;
const SND_PCM_FORMAT_S16_LE: c_int = 2;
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

/// An open interleaved S16_LE PCM.
pub struct Pcm {
    api: &'static Api,
    pcm: PcmPtr,
    pub channels: u32,
    pub rate: u32,
}

// SAFETY: a PCM handle is used from one thread at a time (methods take &mut self).
unsafe impl Send for Pcm {}

impl Pcm {
    pub fn open(
        name: &str,
        dir: Direction,
        channels: u32,
        rate: u32,
        latency_us: u32,
    ) -> Result<Pcm, String> {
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
                SND_PCM_FORMAT_S16_LE,
                SND_PCM_ACCESS_RW_INTERLEAVED,
                channels,
                rate,
                0,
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
            api,
            pcm,
            channels,
            rate,
        })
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

    pub fn write(&mut self, buf: &[i16]) -> Result<usize, String> {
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

    pub fn drain(&mut self) {
        // SAFETY: valid handle.
        unsafe { (self.api.drain)(self.pcm) };
    }
}

impl Drop for Pcm {
    fn drop(&mut self) {
        // SAFETY: valid handle, closed once.
        unsafe { (self.api.close)(self.pcm) };
    }
}
