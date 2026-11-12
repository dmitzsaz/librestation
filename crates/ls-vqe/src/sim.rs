//! Stand-in engine: picks microphone 0, low-passes and decimates it. No echo cancellation —
//! it exists so that capture → engine → ring buffer → clients can be developed and tested
//! without the firmware library.

use crate::resample::Decimator;
use crate::{EngineInfo, OutputKind, VoiceEngine};

pub struct SimVqe {
    info: EngineInfo,
    dec: Decimator,
    raw_dec: Decimator,
    omni: Vec<f32>,
    raw: Vec<f32>,
    scratch: Vec<f32>,
}

impl SimVqe {
    pub fn new(
        mics: usize,
        speakers: usize,
        input_rate: u32,
        output_rate: u32,
        chunk: usize,
    ) -> Result<Self, String> {
        if mics == 0 || output_rate == 0 || !input_rate.is_multiple_of(output_rate) {
            return Err(format!(
                "sim engine: unsupported {mics} mics, {input_rate}->{output_rate} Hz"
            ));
        }
        let factor = (input_rate / output_rate) as usize;
        if !chunk.is_multiple_of(factor) {
            return Err(format!(
                "sim engine: chunk {chunk} not a multiple of {factor}"
            ));
        }
        Ok(SimVqe {
            info: EngineInfo {
                input_rate,
                output_rate,
                chunk,
                frame: chunk / factor,
                mics,
                speakers,
            },
            dec: Decimator::new(factor),
            raw_dec: Decimator::new(factor),
            omni: Vec::new(),
            raw: Vec::new(),
            scratch: Vec::with_capacity(chunk),
        })
    }
}

impl VoiceEngine for SimVqe {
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
                "sim engine: got {}/{} samples, need {}/{}",
                mics.len(),
                spk.len(),
                chunk * nm,
                chunk * ns
            ));
        }
        self.scratch.clear();
        self.scratch.extend(mics.chunks_exact(nm).map(|f| f[0]));
        self.omni.clear();
        self.dec.push(&self.scratch, &mut self.omni);
        self.raw.clear();
        self.raw_dec.push(&self.scratch, &mut self.raw);
        Ok(())
    }

    fn output(&self, kind: OutputKind) -> &[f32] {
        match kind {
            OutputKind::Omni | OutputKind::OmniGain => &self.omni,
            OutputKind::RawMainMic => &self.raw,
            _ => &[],
        }
    }

    fn name(&self) -> &str {
        "sim"
    }
}
