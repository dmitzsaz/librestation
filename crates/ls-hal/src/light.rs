//! Ambient light sensor: LTR-308, IIO device named `light-sensor-top`.
//! `in_intensity_input` is already scaled/offset by `S80light-sensor` (scale 2.25, offset
//! from calibration); it reads 0 in a dark room.

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

pub trait LightSensor: Send {
    /// Current illuminance (sensor units ≈ lux), `None` if unreadable.
    fn read(&mut self) -> Option<f32>;
}

pub struct IioLight {
    path: PathBuf,
}

impl IioLight {
    /// Locates `/sys/bus/iio/devices/*/name == name`.
    pub fn find(name: &str) -> Option<Self> {
        for e in std::fs::read_dir("/sys/bus/iio/devices").ok()?.flatten() {
            if std::fs::read_to_string(e.path().join("name"))
                .unwrap_or_default()
                .trim()
                == name
            {
                return Some(IioLight {
                    path: e.path().join("in_intensity_input"),
                });
            }
        }
        None
    }
    pub fn at(path: impl AsRef<Path>) -> Self {
        IioLight {
            path: path.as_ref().to_path_buf(),
        }
    }
}

impl LightSensor for IioLight {
    fn read(&mut self) -> Option<f32> {
        std::fs::read_to_string(&self.path)
            .ok()?
            .trim()
            .parse()
            .ok()
    }
}

/// Simulator: value settable from tests / the `sim.light` API.
#[derive(Clone, Default)]
pub struct SimLight(pub Arc<Mutex<f32>>);

impl LightSensor for SimLight {
    fn read(&mut self) -> Option<f32> {
        Some(*self.0.lock().unwrap())
    }
}

pub const LIGHT_SENSOR_NAME: &str = "light-sensor-top";
