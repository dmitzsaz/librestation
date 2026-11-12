//! LED brightness through `/sys/class/backlight/fbN/brightness` (0..255). Stock init scripts
//! fade the screen with it; at night the screen backlight was observed at 0.

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

pub trait Backlight: Send {
    fn set(&mut self, level: u8) -> std::io::Result<()>;
    fn get(&mut self) -> Option<u8>;
}

pub struct SysfsBacklight {
    dir: PathBuf,
    last: Option<u8>,
}

impl SysfsBacklight {
    /// `fb` is the framebuffer device name, e.g. `fb1`.
    pub fn for_fb(fb: &str) -> Self {
        SysfsBacklight {
            dir: Path::new("/sys/class/backlight").join(fb),
            last: None,
        }
    }
}

impl Backlight for SysfsBacklight {
    fn set(&mut self, level: u8) -> std::io::Result<()> {
        if self.last == Some(level) {
            return Ok(());
        }
        std::fs::write(self.dir.join("brightness"), level.to_string())?;
        self.last = Some(level);
        Ok(())
    }
    fn get(&mut self) -> Option<u8> {
        std::fs::read_to_string(self.dir.join("brightness"))
            .ok()?
            .trim()
            .parse()
            .ok()
    }
}

#[derive(Clone, Default)]
pub struct SimBacklight(pub Arc<Mutex<Option<u8>>>);

impl Backlight for SimBacklight {
    fn set(&mut self, level: u8) -> std::io::Result<()> {
        *self.0.lock().unwrap() = Some(level);
        Ok(())
    }
    fn get(&mut self) -> Option<u8> {
        *self.0.lock().unwrap()
    }
}
