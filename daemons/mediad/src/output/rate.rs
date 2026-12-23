//! Load libsamplerate only for streams that need conversion. At 48 kHz
//! the decoder's samples go directly to the processing stage.
use libloading::Library;
use ls_ipc::room::RATE;
use std::ffi::{c_int, c_long, c_void};

#[derive(Default)]
#[repr(C)]
struct Data {
    input: *const f32,
    output: *mut f32,
    frames: c_long,
    capacity: c_long,
    used: c_long,
    written: c_long,
    end: c_int,
    ratio: f64,
}
type Handle = *mut c_void;
const LIBRARY: &str = if cfg!(target_os = "macos") {
    "libsamplerate.0.dylib"
} else {
    "libsamplerate.so.0"
};
pub struct Converter {
    state: Handle,
    run: unsafe extern "C" fn(Handle, *mut Data) -> c_int,
    delete: unsafe extern "C" fn(Handle) -> Handle,
    _lib: Library,
    rate: u32,
    received: u64,
    emitted: u64,
    buffer: Vec<f32>,
}
impl Drop for Converter {
    fn drop(&mut self) {
        // SAFETY: sole owner, library kept alive for the lifetime of the handle.
        unsafe {
            (self.delete)(self.state);
        }
    }
}

impl Converter {
    pub fn new(rate: u32) -> Result<Self, String> {
        // SAFETY: documented libsamplerate C ABI. Two interleaved channels.
        unsafe {
            let lib = Library::new(LIBRARY).map_err(|e| e.to_string())?;
            let create = lib
                .get::<unsafe extern "C" fn(c_int, c_int, *mut c_int) -> Handle>(b"src_new\0")
                .map_err(|e| e.to_string())?;
            let run = *lib.get(b"src_process\0").map_err(|e| e.to_string())?;
            let delete = *lib.get(b"src_delete\0").map_err(|e| e.to_string())?;
            let mut error = 0;
            const SRC_SINC_MEDIUM_QUALITY: c_int = 1;
            let state = create(SRC_SINC_MEDIUM_QUALITY, 2, &mut error);
            if state.is_null() {
                return Err(format!("src_new: {error}"));
            }
            Ok(Self {
                state,
                run,
                delete,
                _lib: lib,
                rate,
                received: 0,
                emitted: 0,
                buffer: Vec::new(),
            })
        }
    }

    pub fn process(&mut self, input: &[f32], end: bool) -> Result<&[f32], String> {
        let ratio = RATE as f64 / self.rate as f64;
        // Includes the filter tail even for the largest supported upsampling ratio.
        self.buffer.resize(
            2 * ((input.len() as f64 * 0.5 * ratio).ceil() as usize + 512),
            0.,
        );
        let mut data = Data {
            input: input.as_ptr(),
            output: self.buffer.as_mut_ptr(),
            frames: (input.len() / 2) as _,
            capacity: (self.buffer.len() / 2) as _,
            end: end.into(),
            ratio,
            ..Default::default()
        };
        // SAFETY: disjoint slices sized for exactly the declared frame counts.
        let error = unsafe { (self.run)(self.state, &mut data) };
        if error != 0 || data.used != data.frames || !(0..data.capacity).contains(&data.written) {
            return Err(format!("resampling error {error}"));
        }
        self.received += data.used as u64;
        // Floating-point phase accumulation can return one extra frame on
        // drain (44.1 -> 48 kHz). Round only once, over the complete stream.
        let mut frames = data.written as u64;
        if end {
            let length = (self.received * RATE as u64).div_ceil(self.rate as u64);
            frames = frames.min(length.saturating_sub(self.emitted));
        }
        self.emitted += frames;
        Ok(&self.buffer[..2 * frames as usize])
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn rate_and_tail() {
        // Only the optional system library may be absent. Broken symbols,
        // initialization and processing failures must still fail this test.
        if let Err(e) = unsafe { Library::new(LIBRARY) } {
            eprintln!("optional {LIBRARY} unavailable: {e}");
            return;
        }
        for rate in [8000, 44100, 96000, 192000] {
            let mut converter = Converter::new(rate).unwrap();
            let mut out = Vec::new();
            let tone = if rate == 8000 { 1000. } else { 18000. };
            let input: Vec<_> = (0..rate)
                .flat_map(|i| {
                    [(std::f64::consts::TAU * tone * i as f64 / rate as f64).sin() as f32; 2]
                })
                .collect();
            for chunk in input.chunks(512) {
                out.extend_from_slice(converter.process(chunk, false).unwrap());
            }
            out.extend_from_slice(converter.process(&[], true).unwrap());
            assert_eq!(out.len(), 2 * RATE as usize, "{rate}");
            // Exclude the filter transients at both ends.
            let mid = &out[960..out.len() - 960];
            let power = mid.iter().map(|&x| f64::from(x).powi(2)).sum::<f64>() / mid.len() as f64;
            assert!((power - 0.5).abs() < 0.01, "{rate}: {power}");
        }
    }
}
