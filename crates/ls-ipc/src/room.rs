//! Numeric description shared by the capture and music services. Channel
//! numbers refer to the two already separated, interleaved channel groups.
use serde::{Deserialize, Serialize};
use std::path::Path;

pub const MAX_BANDS: usize = 24;
pub const RATE: u32 = 48_000;
pub const ORION: &str = include_str!("../../../deploy/alsa/room/profiles/orion.json");

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Profile {
    pub version: u8,
    pub model: String,
    pub playback_hz: u32,
    pub capture_hz: u32,
    pub microphones: Vec<usize>,
    pub bass_references: [usize; 2],
    pub analysis_hz: u32,
    pub window_frames: usize,
    pub center_bins: Vec<usize>,
    pub min_coherence: f64,
    pub max_cut_db: f64,
    pub q: f64,
}

impl Profile {
    /// An explicitly selected, compatible local description takes precedence.
    /// A missing model must never silently select another station's geometry.
    pub fn load(model: &str, directory: &Path) -> Result<Self, String> {
        if model.is_empty()
            || model.len() > 48
            || !model
                .bytes()
                .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == b'-')
        {
            return Err("invalid room profile name".into());
        }
        let path = directory.join(format!("{model}.json"));
        let text = match std::fs::read_to_string(path) {
            Ok(data) => data,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound && model == "orion" => {
                ORION.to_owned()
            }
            Err(e) => return Err(format!("room profile {model}: {e}")),
        };
        let p: Self = serde_json::from_str(&text).map_err(|e| e.to_string())?;
        if p.model != model || !p.valid() {
            return Err(format!("incompatible room profile for {model}"));
        }
        Ok(p)
    }

    pub fn valid(&self) -> bool {
        // This revision uses a 12:1 decimator and a 128 ms analysis window.
        self.version == 1
            && self.playback_hz == RATE
            && self.capture_hz == 96000
            && self.analysis_hz == 8000
            && self.window_frames == 1024
            && (3..=8).contains(&self.microphones.len())
            && self
                .microphones
                .iter()
                .enumerate()
                .all(|(i, m)| *m < 16 && !self.microphones[..i].contains(m))
            && self.bass_references[0] != self.bass_references[1]
            && self.bass_references.iter().all(|r| *r < 16)
            && (1..=MAX_BANDS).contains(&self.center_bins.len())
            && self.center_bins.iter().all(|k| (12..=82).contains(k))
            && self.center_bins.windows(2).all(|p| p[1] >= p[0] + 2)
            && (0.6..=1.0).contains(&self.min_coherence)
            && (0.0..=4.0).contains(&self.max_cut_db)
            && (3.0..=12.0).contains(&self.q)
    }

    pub fn supports_capture(&self, rate: u32, mics: usize, refs: usize) -> bool {
        self.capture_hz == rate
            && self.microphones.iter().all(|&i| i < mics)
            && self.bass_references.iter().all(|&i| i < refs)
    }

    pub fn hz(&self, k: usize) -> f64 {
        k as f64 * self.analysis_hz as f64 / self.window_frames as f64
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Switch {
    pub enabled: bool,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Observation {
    pub epoch: u64,
    /// Per-band local excess in dB. None means insufficient evidence.
    pub excess: Vec<Option<f64>>,
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn local_override_is_validated_and_model_specific() {
        let path = std::env::temp_dir().join(format!("ls-profile-{}", std::process::id()));
        std::fs::create_dir(&path).unwrap();
        let base = Profile::load("orion", &path).unwrap();
        assert_eq!(base.hz(37), 289.0625);
        assert!(Profile::load("midi", &path).is_err());
        assert!(Profile::load("../orion", &path).is_err());
        let file = path.join("midi.json");
        std::fs::write(&file, ORION).unwrap();
        assert!(Profile::load("midi", &path).is_err());
        let other = ORION.replace("orion", "midi").replace("6.0\n", "5.0\n");
        std::fs::write(&file, other).unwrap();
        assert_eq!(Profile::load("midi", &path).unwrap().q, 5.);
        let mut bad = base;
        bad.center_bins[0] = usize::MAX;
        std::fs::write(path.join("orion.json"), serde_json::to_vec(&bad).unwrap()).unwrap();
        assert!(Profile::load("orion", &path).is_err());
        std::fs::remove_dir_all(path).unwrap();
    }
}
