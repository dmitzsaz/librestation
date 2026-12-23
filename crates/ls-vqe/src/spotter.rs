//! Orion firmware spotter, build 3322101745. Run in a child process:
//! the vendor library can terminate its caller on an internal error.
use std::ffi::{c_char, c_int, c_void, CString};
use std::path::Path;
use std::ptr::{null_mut, NonNull};

type Handle = *mut c_void;
type Free = unsafe extern "C" fn(Handle);

pub const FRAME: usize = 512;

struct Owned(NonNull<c_void>, Free);

impl Drop for Owned {
    fn drop(&mut self) {
        // SAFETY: each handle has a single owner and its matching destructor.
        unsafe { (self.1)(self.0.as_ptr()) };
    }
}

pub struct Spotter {
    detector: Owned,
    // The configuration must outlive the detector.
    _config: Owned,
    channels: usize,
    submit: unsafe extern "C" fn(Handle, *const i16, usize),
    event: unsafe extern "C" fn(Handle) -> c_int,
}

impl Spotter {
    pub fn open(dir: &Path, with_bnr: bool) -> Result<Self, String> {
        let lib = super::yandex::firmware()?;
        macro_rules! symbol {
            ($name:literal) => {
                // SAFETY: Orion C ABI. The firmware remains loaded for the process lifetime.
                *unsafe { lib.get(concat!($name, "\0").as_bytes()) }
                    .map_err(|_| concat!("missing ", $name))?
            };
        }
        let required: unsafe extern "C" fn(*const c_char, *mut *mut c_int) =
            symbol!("spotter_required_channel_count_from_dirname");
        let read: unsafe extern "C" fn(*const c_char, *mut *mut c_char) -> Handle =
            symbol!("spotter_conf_read");
        let rate: unsafe extern "C" fn(Handle) -> c_int =
            symbol!("spotter_conf_native_sample_rate");
        let create: unsafe extern "C" fn(
            Handle,
            c_int,
            c_int,
            *const c_int,
            *mut *mut c_char,
            Handle,
            c_int,
        ) -> Handle = symbol!("spotter_create_multichannel");
        let release: Free = symbol!("spotter_conf_free");
        let destroy: Free = symbol!("spotter_destroy");
        let dir = CString::new(dir.as_os_str().as_encoded_bytes()).map_err(|e| e.to_string())?;
        let ids: &[c_int] = if with_bnr { &[0, 3, 4] } else { &[0, 4] };
        let mut counts = null_mut();
        let mut error = null_mut();
        // SAFETY: valid NUL-terminated directory. The firmware returns six channel
        // counts and optional error strings allocated with malloc. All pointers
        // are checked before use. Channel IDs refer to static slices.
        let (detector, config) = unsafe {
            required(dir.as_ptr(), &mut counts);
            if counts.is_null() {
                return Err("missing spotter layout".into());
            }
            let valid = (0..6).all(|i| *counts.add(i) == i32::from(ids.contains(&(i as i32))));
            libc::free(counts.cast());
            if !valid {
                return Err("unsupported spotter layout".into());
            }
            let cfg = read(dir.as_ptr(), &mut error);
            libc::free(error.cast());
            let config = Owned(NonNull::new(cfg).ok_or("invalid spotter config")?, release);
            if rate(cfg) != 16_000 {
                return Err("unsupported spotter sample rate".into());
            }
            error = null_mut();
            let det = create(
                cfg,
                16_000,
                ids.len() as i32,
                ids.as_ptr(),
                &mut error,
                null_mut(),
                1,
            );
            libc::free(error.cast());
            (
                Owned(NonNull::new(det).ok_or("spotter creation failed")?, destroy),
                config,
            )
        };
        Ok(Self {
            detector,
            _config: config,
            channels: ids.len(),
            submit: symbol!("spotter_submit_raw_data"),
            event: symbol!("spotter_get_next_event"),
        })
    }

    /// Interleaved S16LE Omni, optional BNR, RawMainMic.
    pub fn feed(&mut self, pcm: &[i16]) -> Result<bool, String> {
        if pcm.len() != FRAME * self.channels {
            return Err("wrong spotter frame size".into());
        }
        let d = self.detector.0.as_ptr();
        // SAFETY: the live detector consumes this entire block synchronously.
        unsafe { (self.submit)(d, pcm.as_ptr(), std::mem::size_of_val(pcm)) };
        // SAFETY: the handle remains live and exclusively borrowed while draining.
        confirmation(self.channels == 3, || unsafe { (self.event)(d) })
    }
}

fn confirmation(second_stage: bool, mut next: impl FnMut() -> i32) -> Result<bool, String> {
    let mut hit = false;
    for _ in 0..32 {
        match next() {
            0 | 4 => return Ok(hit), // need more samples
            1 | 3 | 6 => (),         // subhit, pending verification, rejected
            2 => hit |= !second_stage,
            5 => hit |= second_stage,
            event => return Err(format!("unknown spotter event {event}")),
        }
    }
    Err("spotter event queue did not drain".into())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_final_confirmation_wakes_the_assistant() {
        let check = |second, events: &[i32]| {
            let mut it = events.iter();
            confirmation(second, || *it.next().unwrap()).unwrap()
        };
        assert!(!check(true, &[1, 2, 3, 4]));
        assert!(!check(true, &[6, 0]));
        assert!(check(true, &[5, 0]));
        assert!(check(false, &[1, 2, 0]));
        assert!(confirmation(false, || 1).is_err());
    }
}
