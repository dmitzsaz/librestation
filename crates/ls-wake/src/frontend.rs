//! The TFLite Micro audio frontend (C, vendored in `csrc/`), as microWakeWord trains with it.

use std::os::raw::{c_int, c_void};

extern "C" {
    fn mww_frontend_new() -> *mut c_void;
    fn mww_frontend_process(
        p: *mut c_void,
        samples: *const i16,
        n: usize,
        used: *mut usize,
        out: *mut u16,
    ) -> c_int;
    fn mww_frontend_reset(p: *mut c_void);
    fn mww_frontend_free(p: *mut c_void);
}

pub const CHANNELS: usize = 40;
/// Samples per feature step (10 ms at 16 kHz).
pub const STEP: usize = 160;
/// Frontend output → the float features the models were trained on.
pub const FEATURE_SCALE: f32 = 0.0390625;

pub struct Frontend(*mut c_void);

// SAFETY: the state is owned exclusively by this handle.
unsafe impl Send for Frontend {}

impl Frontend {
    pub fn new() -> Frontend {
        // SAFETY: plain constructor; null only on allocation failure.
        let p = unsafe { mww_frontend_new() };
        assert!(!p.is_null(), "audio frontend allocation failed");
        Frontend(p)
    }

    /// Feeds 16 kHz audio (any chunk size); calls `out` with each new 40-channel feature frame
    /// (float scale). Every sample is consumed: the C frontend keeps partial windows itself, so
    /// a chunk that is not a multiple of 160 samples continues seamlessly in the next call.
    pub fn feed(&mut self, mut pcm: &[i16], mut out: impl FnMut(&[f32; CHANNELS])) {
        let mut raw = [0u16; CHANNELS];
        while !pcm.is_empty() {
            let n_in = pcm.len().min(STEP);
            let mut used = 0usize;
            // SAFETY: valid handle, `pcm` holds at least `n_in` samples, `raw` has room for 40.
            let n = unsafe {
                mww_frontend_process(self.0, pcm.as_ptr(), n_in, &mut used, raw.as_mut_ptr())
            };
            if n as usize == CHANNELS {
                out(&raw.map(|v| v as f32 * FEATURE_SCALE));
            }
            if used == 0 {
                log::error!(
                    "audio frontend made no progress; dropping {} samples",
                    pcm.len()
                );
                return;
            }
            pcm = &pcm[used.min(pcm.len())..];
        }
    }

    pub fn reset(&mut self) {
        // SAFETY: valid handle.
        unsafe { mww_frontend_reset(self.0) }
    }
}

impl Default for Frontend {
    fn default() -> Self {
        Self::new()
    }
}

impl Drop for Frontend {
    fn drop(&mut self) {
        // SAFETY: valid handle, freed once.
        unsafe { mww_frontend_free(self.0) }
    }
}
