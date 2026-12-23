//! Firmware VQE (`/system/vendor/quasar/libs/libyandex_evil.so`) through `dlopen`.
//!
//! Prototypes as used by stock `maind` (docs/research/orion-vqe.md):
//!
//! ```c
//! Error* YandexVqeC_Config_CreateFromPreset(const char* preset, Config** out);
//! void   YandexVqeC_Config_Free(Config*);
//! int    YandexVqeC_Config_GetInputChunkSize(const Config*);   // (in_rate / process_rate) * frame
//! int    YandexVqeC_Config_GetProcessingFrame(const Config*);  // output samples per channel
//! int    YandexVqeC_Config_GetMicsCount(const Config*);
//! int    YandexVqeC_Config_GetSpeakersCount(const Config*);
//! int    YandexVqeC_Config_GetInputSamplingRate(const Config*);
//! int    YandexVqeC_Config_GetOutputSamplingRate(const Config*);
//! Error* YandexVqeC_Create(const Config*, const char* models_dir,
//!                          size_t n_pairs, const char* const* name_path_pairs, Vqe** out);
//! void   YandexVqeC_Free(Vqe*);
//! Error* YandexVqeC_Process(Vqe*, const float* mics, size_t n_mic_floats,
//!                           const float* spk, size_t n_spk_floats);   // frame-interleaved
//! Error* YandexVqeC_GetOutputChannelData(Vqe*, int type, size_t idx, const float** data, size_t* n);
//! Error* YandexVqeC_SetASRMode(Vqe*, int);             // stock: 1
//! Error* YandexVqeC_SetCommunicationMode(Vqe*, int);   // 0 none, 1 regular call, 2 baby monitor
//! Error* YandexVqeC_SetSpeakerVolume(Vqe*, int level); // capability Level, not percent/ALSA
//! Error* YandexVqeC_SetLoggerHandler(void (*)(int prio, const char* msg));
//! const char* YandexVqeC_Error_GetMessage(const Error*);
//! void   YandexVqeC_Error_Free(Error*);
//! ```
//!
//! The sequence mirrors stock: the `orion` preset is built into the library (its name is
//! assembled by instructions, so `strings` does not show it); CPU path; 6 mic + 7 reference
//! channels; 3072 input frames @ 96 kHz → 512 output samples @ 16 kHz; outputs `vqe_0` = type 6,
//! `vqe_bnr` = 8, `vqe_gain` = 9 (×50 applied inside the library). See the Orion voice tests.

use crate::{EngineInfo, OutputKind, VoiceEngine};
use libloading::os::unix::{Library, RTLD_GLOBAL, RTLD_NOW};
use std::ffi::{c_char, c_int, c_void, CStr, CString};
use std::path::Path;
use std::ptr;
use std::sync::OnceLock;

pub const LIB_DIR: &str = "/system/vendor/quasar/libs";

type P = *mut c_void;
type LogFn = unsafe extern "C" fn(c_int, *const c_char);

/// Library log messages → our log. Priority is an ASCII letter in the low byte (T/D/I/W/E).
unsafe extern "C" fn vqe_log(prio: c_int, msg: *const c_char) {
    if msg.is_null() {
        return;
    }
    // SAFETY: the library passes a NUL-terminated string valid for the call.
    let m = unsafe { CStr::from_ptr(msg) }.to_string_lossy();
    match (prio & 0xff) as u8 {
        b'E' => log::error!("vqe: {m}"),
        b'W' => log::warn!("vqe: {m}"),
        b'I' => log::info!("vqe: {m}"),
        _ => log::debug!("vqe: {m}"),
    }
}

#[derive(Clone, Copy)]
struct Api {
    cfg_from_preset: unsafe extern "C" fn(*const c_char, *mut P) -> P,
    cfg_free: unsafe extern "C" fn(P),
    cfg_chunk: unsafe extern "C" fn(P) -> c_int,
    cfg_frame: unsafe extern "C" fn(P) -> c_int,
    cfg_mics: Option<unsafe extern "C" fn(P) -> c_int>,
    cfg_spk: Option<unsafe extern "C" fn(P) -> c_int>,
    cfg_in_rate: Option<unsafe extern "C" fn(P) -> c_int>,
    cfg_out_rate: Option<unsafe extern "C" fn(P) -> c_int>,
    create: unsafe extern "C" fn(P, *const c_char, usize, *const c_void, *mut P) -> P,
    free: unsafe extern "C" fn(P),
    process: unsafe extern "C" fn(P, *const f32, usize, *const f32, usize) -> P,
    output: unsafe extern "C" fn(P, c_int, usize, *mut *const f32, *mut usize) -> P,
    omni_index: Option<unsafe extern "C" fn(P, *mut c_int) -> P>,
    health: Option<unsafe extern "C" fn(P, *mut *const f32, *mut usize) -> P>,
    set_asr_mode: Option<unsafe extern "C" fn(P, c_int) -> P>,
    set_comm_mode: Option<unsafe extern "C" fn(P, c_int) -> P>,
    set_speaker_volume: Option<unsafe extern "C" fn(P, c_int) -> P>,
    set_logger: Option<unsafe extern "C" fn(LogFn) -> P>,
    err_msg: unsafe extern "C" fn(P) -> *const c_char,
    err_free: unsafe extern "C" fn(P),
}

fn open_global(path: &str) -> Result<Library, String> {
    // SAFETY: firmware libraries have no initialiser preconditions; never unloaded.
    unsafe { Library::open(Some(path), RTLD_NOW | RTLD_GLOBAL) }
        .map_err(|e| format!("dlopen {path}: {e}"))
}

pub(super) fn firmware() -> Result<&'static Library, String> {
    static LIB: OnceLock<Result<Library, String>> = OnceLock::new();
    LIB.get_or_init(|| {
        let dir = std::env::var("LS_VQE_LIB_DIR").unwrap_or_else(|_| LIB_DIR.to_string());
        // libyandex_evil.so needs libtflite.so from the same directory, which is not on the
        // loader path; load it globally first (and libiconv where present).
        if let Ok(l) = open_global(&format!("{dir}/libiconv.so")) {
            std::mem::forget(l);
        }
        std::mem::forget(open_global(&format!("{dir}/libtflite.so"))?);
        open_global(&format!("{dir}/libyandex_evil.so"))
    })
    .as_ref()
    .map_err(Clone::clone)
}

fn api() -> Result<Api, String> {
    static API: OnceLock<Result<Api, String>> = OnceLock::new();
    API.get_or_init(|| {
        let lib = firmware()?;
        macro_rules! req {
            ($n:literal) => {
                // SAFETY: prototype documented in the module header.
                *unsafe { lib.get(concat!($n, "\0").as_bytes()) }
                    .map_err(|_| format!("missing symbol {}", $n))?
            };
        }
        macro_rules! opt {
            ($n:literal) => {
                // SAFETY: as above.
                unsafe { lib.get(concat!($n, "\0").as_bytes()) }
                    .ok()
                    .map(|s| *s)
            };
        }
        let api = Api {
            cfg_from_preset: req!("YandexVqeC_Config_CreateFromPreset"),
            cfg_free: req!("YandexVqeC_Config_Free"),
            cfg_chunk: req!("YandexVqeC_Config_GetInputChunkSize"),
            cfg_frame: req!("YandexVqeC_Config_GetProcessingFrame"),
            cfg_mics: opt!("YandexVqeC_Config_GetMicsCount"),
            cfg_spk: opt!("YandexVqeC_Config_GetSpeakersCount"),
            cfg_in_rate: opt!("YandexVqeC_Config_GetInputSamplingRate"),
            cfg_out_rate: opt!("YandexVqeC_Config_GetOutputSamplingRate"),
            create: req!("YandexVqeC_Create"),
            free: req!("YandexVqeC_Free"),
            process: req!("YandexVqeC_Process"),
            output: req!("YandexVqeC_GetOutputChannelData"),
            omni_index: opt!("YandexVqeC_GetOmniMicIndex"),
            health: opt!("YandexVqeC_GetMicHealthConfidences"),
            set_asr_mode: opt!("YandexVqeC_SetASRMode"),
            set_comm_mode: opt!("YandexVqeC_SetCommunicationMode"),
            set_speaker_volume: opt!("YandexVqeC_SetSpeakerVolume"),
            set_logger: opt!("YandexVqeC_SetLoggerHandler"),
            err_msg: req!("YandexVqeC_Error_GetMessage"),
            err_free: req!("YandexVqeC_Error_Free"),
        };
        Ok(api)
    })
    .clone()
}

impl Api {
    /// Consumes a returned error object.
    fn check(&self, e: P) -> Result<(), String> {
        if e.is_null() {
            return Ok(());
        }
        // SAFETY: `e` is a live error returned by the library, read then freed once.
        let msg = unsafe {
            let m = (self.err_msg)(e);
            let s = if m.is_null() {
                String::new()
            } else {
                CStr::from_ptr(m).to_string_lossy().into_owned()
            };
            (self.err_free)(e);
            s
        };
        Err(msg)
    }
}

pub struct YandexVqe {
    api: Api,
    cfg: P,
    vqe: P,
    info: EngineInfo,
    processed: bool,
}

// SAFETY: used by one thread at a time (all engine calls take &mut self / happen on the owner).
unsafe impl Send for YandexVqe {}

/// What `probe` reports about a preset.
#[derive(Debug, Clone, serde::Serialize)]
pub struct PresetInfo {
    pub preset: String,
    pub chunk: i32,
    pub frame: i32,
    pub mics: Option<i32>,
    pub speakers: Option<i32>,
    pub input_rate: Option<i32>,
    pub output_rate: Option<i32>,
}

/// Creates and frees a config only: pure computation, no audio devices touched.
pub fn probe(preset: &str) -> Result<PresetInfo, String> {
    let api = api()?;
    let name = CString::new(preset).map_err(|e| e.to_string())?;
    let mut cfg: P = ptr::null_mut();
    // SAFETY: NUL-terminated name, out-pointer to a local.
    api.check(unsafe { (api.cfg_from_preset)(name.as_ptr(), &mut cfg) })?;
    if cfg.is_null() {
        return Err("no config".into());
    }
    // SAFETY: valid config for all getters; freed once at the end.
    let info = unsafe {
        PresetInfo {
            preset: preset.into(),
            chunk: (api.cfg_chunk)(cfg),
            frame: (api.cfg_frame)(cfg),
            mics: api.cfg_mics.map(|f| f(cfg)),
            speakers: api.cfg_spk.map(|f| f(cfg)),
            input_rate: api.cfg_in_rate.map(|f| f(cfg)),
            output_rate: api.cfg_out_rate.map(|f| f(cfg)),
        }
    };
    // SAFETY: created above, freed once.
    unsafe { (api.cfg_free)(cfg) };
    Ok(info)
}

impl YandexVqe {
    pub fn new(
        preset: &str,
        models: &Path,
        mics: Option<usize>,
        speakers: Option<usize>,
    ) -> Result<Self, String> {
        let api = api()?;
        if let Some(f) = api.set_logger {
            // SAFETY: `vqe_log` matches the callback ABI used by stock maind and lives forever.
            if let Err(e) = api.check(unsafe { f(vqe_log) }) {
                log::warn!("vqe logger: {e}");
            }
        }
        let name = CString::new(preset).map_err(|e| e.to_string())?;
        let models_c = CString::new(models.as_os_str().to_string_lossy().as_bytes())
            .map_err(|e| e.to_string())?;
        let mut me = YandexVqe {
            api,
            cfg: ptr::null_mut(),
            vqe: ptr::null_mut(),
            info: EngineInfo {
                input_rate: 0,
                output_rate: 0,
                chunk: 0,
                frame: 0,
                mics: 0,
                speakers: 0,
            },
            processed: false,
        };
        // SAFETY: NUL-terminated preset, out-pointer to a field; a config set together with an
        // error is freed by Drop.
        api.check(unsafe { (api.cfg_from_preset)(name.as_ptr(), &mut me.cfg) })
            .map_err(|e| format!("preset {preset}: {e}"))?;
        if me.cfg.is_null() {
            return Err(format!("preset {preset}: no config"));
        }
        let cfg = me.cfg;
        // SAFETY: valid config.
        let (chunk, frame) = unsafe { ((api.cfg_chunk)(cfg), (api.cfg_frame)(cfg)) };
        let get = |f: Option<unsafe extern "C" fn(P) -> c_int>| {
            f.map(|f| unsafe { f(cfg) }).filter(|v| *v > 0)
        };
        let lib_mics = get(api.cfg_mics).map(|v| v as usize);
        let lib_spk = get(api.cfg_spk).map(|v| v as usize);
        let mics = mics
            .or(lib_mics)
            .ok_or("mic count unknown: set it in the config")?;
        let speakers = speakers
            .or(lib_spk)
            .ok_or("speaker count unknown: set it in the config")?;
        if let (Some(l), true) = (lib_mics, lib_mics != Some(mics)) {
            log::warn!("vqe: preset reports {l} mics, config says {mics}");
        }
        if chunk <= 0 || frame <= 0 {
            return Err(format!("preset {preset}: chunk {chunk}, frame {frame}"));
        }
        me.info = EngineInfo {
            input_rate: get(api.cfg_in_rate).unwrap_or(96000) as u32,
            output_rate: get(api.cfg_out_rate).unwrap_or(16000) as u32,
            chunk: chunk as usize,
            frame: frame as usize,
            mics,
            speakers,
        };
        // SAFETY: valid config, NUL-terminated directory, no extra settings, out-pointer.
        api.check(unsafe { (api.create)(cfg, models_c.as_ptr(), 0, ptr::null(), &mut me.vqe) })
            .map_err(|e| format!("YandexVqeC_Create: {e}"))?;
        if me.vqe.is_null() {
            return Err("YandexVqeC_Create: no instance".into());
        }
        // Stock order after Create: ASR mode, communication mode, speaker volume.
        let vqe = me.vqe;
        for (name, f, v) in [
            ("SetASRMode", api.set_asr_mode, 1),
            ("SetCommunicationMode", api.set_comm_mode, 0),
            ("SetSpeakerVolume", api.set_speaker_volume, 500),
        ] {
            if let Some(f) = f {
                // SAFETY: valid instance; integer argument.
                if let Err(e) = api.check(unsafe { f(vqe, v) }) {
                    log::warn!("vqe {name}({v}): {e}");
                }
            }
        }
        log::info!("vqe: preset {preset} {:?}", me.info);
        Ok(me)
    }
}

impl VoiceEngine for YandexVqe {
    fn info(&self) -> EngineInfo {
        self.info
    }

    fn process(&mut self, mics: &[f32], spk: &[f32]) -> Result<(), String> {
        let EngineInfo {
            chunk,
            mics: nm,
            speakers: ns,
            ..
        } = self.info;
        if mics.len() != chunk * nm || spk.len() != chunk * ns {
            return Err(format!(
                "vqe: got {}/{} samples, need {}/{}",
                mics.len(),
                spk.len(),
                chunk * nm,
                chunk * ns
            ));
        }
        self.processed = false;
        // SAFETY: valid instance; buffers hold exactly the sample counts passed.
        let e = unsafe {
            (self.api.process)(self.vqe, mics.as_ptr(), mics.len(), spk.as_ptr(), spk.len())
        };
        self.api.check(e)?;
        self.processed = true;
        Ok(())
    }

    fn output(&self, kind: OutputKind) -> &[f32] {
        if !self.processed {
            return &[];
        }
        let mut d: *const f32 = ptr::null();
        let mut n = 0usize;
        // SAFETY: valid instance, out-pointers to locals.
        let e = unsafe { (self.api.output)(self.vqe, kind.type_id(), 0, &mut d, &mut n) };
        if self.api.check(e).is_err() || d.is_null() || n == 0 {
            return &[];
        }
        // SAFETY: the library owns `n` floats valid until the next Process (needs &mut self).
        unsafe { std::slice::from_raw_parts(d, n) }
    }

    fn mic_health(&self) -> Option<(usize, Vec<f32>)> {
        if !self.processed {
            return None;
        }
        let mut index = -1;
        let mut data = ptr::null();
        let mut n = 0;
        // SAFETY: live VQE instance, local out-pointers. The returned array
        // belongs to the engine and is copied before the next Process.
        unsafe {
            self.api
                .check((self.api.omni_index?)(self.vqe, &mut index))
                .ok()?;
            self.api
                .check((self.api.health?)(self.vqe, &mut data, &mut n))
                .ok()?;
            if data.is_null() || n != self.info.mics || index as usize >= n {
                return None;
            }
            Some((index as usize, std::slice::from_raw_parts(data, n).to_vec()))
        }
    }

    fn set_speaker_volume(&mut self, level: i32) {
        if let Some(f) = self.api.set_speaker_volume {
            // SAFETY: valid instance; integer argument.
            if let Err(e) = self.api.check(unsafe { f(self.vqe, level) }) {
                log::warn!("vqe SetSpeakerVolume({level}): {e}");
            }
        }
    }

    fn name(&self) -> &str {
        "yandex"
    }
}

impl Drop for YandexVqe {
    fn drop(&mut self) {
        // SAFETY: each handle freed once, instance before its config.
        unsafe {
            if !self.vqe.is_null() {
                (self.api.free)(self.vqe);
            }
            if !self.cfg.is_null() {
                (self.api.cfg_free)(self.cfg);
            }
        }
    }
}
