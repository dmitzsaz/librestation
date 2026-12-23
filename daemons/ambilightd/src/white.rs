//! Orion's white outputs are independent of ledfb. Never change a trigger or
//! take over a partial set of LEDs. On other hardware keep folding W into RGB.
use ls_hal::frame::{AmbientFormat, AmbientFrame, AMBIENT_ZONES};
use ls_hal::sink::Delivery;
use std::fs::{self, File, OpenOptions};
use std::io;
use std::os::unix::fs::FileExt;
use std::path::{Path, PathBuf};
use std::time::Instant;

struct Led {
    path: PathBuf,
    file: Option<File>,
    delivery: Delivery<u8>,
}

impl Led {
    fn open(path: &Path) -> io::Result<File> {
        if fs::read_to_string(path.join("max_brightness"))?.trim() != "255"
            || !fs::read_to_string(path.join("trigger"))?
                .split_whitespace()
                .any(|s| s == "[none]")
        {
            return Err(io::Error::other("unexpected range or active trigger"));
        }
        OpenOptions::new().write(true).open(path.join("brightness"))
    }

    fn set(&mut self, value: u8, now: Instant) {
        let Self {
            path,
            file,
            delivery,
        } = self;
        delivery.deliver(&value, now, "ambient white", || {
            // Revalidate the LED if a transient driver error forced a reopen.
            let f = match file {
                Some(f) => f,
                None => file.insert(Self::open(path)?),
            };
            if let Err(e) = f.write_all_at(format!("{value}\n").as_bytes(), 0) {
                *file = None;
                return Err(io::Error::new(e.kind(), format!("{}: {e}", path.display())));
            }
            Ok(true)
        });
    }
}

// Gamma 2, as for RGB. A zone has two 8-bit outputs, with a combined max of 510.
fn pair(w: u8) -> [u8; 2] {
    let c = u32::from(w);
    let sum = (510 * c * c / (255 * 255)).max(u32::from(w != 0));
    [sum.div_ceil(2) as u8, (sum / 2) as u8]
}

pub struct WhiteLeds(Vec<Led>);

impl WhiteLeds {
    pub fn detect(hardware: bool, format: AmbientFormat, root: &Path) -> Option<Self> {
        if !hardware || format != AmbientFormat::Rgb9le {
            return None;
        }
        let mut leds = Vec::with_capacity(2 * AMBIENT_ZONES);
        for zone in 0..AMBIENT_ZONES {
            for side in ['a', 'b'] {
                let path = root.join(format!("orion:white:ambilight{zone}{side}"));
                let file = match Led::open(&path) {
                    Ok(file) => file,
                    Err(e) => {
                        log::warn!("{}: {e}, using RGB for white", path.display());
                        return None;
                    }
                };
                leds.push(Led {
                    path,
                    file: Some(file),
                    delivery: Delivery::default(),
                });
            }
        }
        log::info!("using {} native white ambilight outputs", leds.len());
        Some(Self(leds))
    }

    pub fn ready(&self) -> bool {
        self.0.iter().all(|led| led.delivery.shown().is_some())
    }

    /// Consume W after effects, transitions and DND. Independent deliveries let
    /// working LEDs go dark even if a different LED is waiting for a retry.
    pub fn take_white(&mut self, frame: &mut AmbientFrame, now: Instant) {
        let (zones, _) = self.0.as_chunks_mut::<2>();
        for (leds, pixel) in zones.iter_mut().zip(&mut frame.px) {
            let levels = pair(std::mem::take(&mut pixel[3]));
            for (led, level) in leds.iter_mut().zip(levels) {
                led.set(level, now);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{effects::Renderer, Config, Daemon};
    use ls_hal::frame::ColorOrder;
    use ls_hal::sink::SimSink;
    use ls_ipc::Server;
    use serde_json::json;
    use std::time::Duration;

    struct Fixture(PathBuf);

    impl Fixture {
        fn new(tag: &str) -> Self {
            let root = std::env::temp_dir().join(format!("ls-w-{}-{tag}", std::process::id()));
            fs::create_dir(&root).unwrap();
            let fixture = Self(root);
            for i in 0..2 * AMBIENT_ZONES {
                let led = fixture.led(i);
                fs::create_dir(&led).unwrap();
                fs::write(led.join("trigger"), "[none] timer heartbeat\n").unwrap();
                fs::write(led.join("max_brightness"), "255\n").unwrap();
                fs::write(led.join("brightness"), "17\n").unwrap();
            }
            fixture
        }

        fn led(&self, i: usize) -> PathBuf {
            self.0.join(format!(
                "orion:white:ambilight{}{}",
                i / 2,
                ['a', 'b'][i % 2]
            ))
        }

        fn read(&self, i: usize) -> u8 {
            fs::read_to_string(self.led(i).join("brightness"))
                .unwrap()
                .lines()
                .next()
                .unwrap()
                .parse()
                .unwrap()
        }

        fn detect(&self) -> Option<WhiteLeds> {
            WhiteLeds::detect(true, AmbientFormat::Rgb9le, &self.0)
        }

        fn assert_all(&self, value: u8) {
            for i in 0..2 * AMBIENT_ZONES {
                assert_eq!(self.read(i), value, "LED {i}");
            }
        }
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            fs::remove_dir_all(&self.0).unwrap();
        }
    }

    #[test]
    fn gamma_and_balanced_pair_cover_the_range() {
        assert_eq!(pair(0), [0, 0]);
        assert_eq!(pair(1), [1, 0]);
        assert_eq!(pair(128), [64, 64]);
        assert_eq!(pair(255), [255, 255]);
        for w in 1..=255 {
            let [a, b] = pair(w);
            assert!(a.abs_diff(b) <= 1);
            assert!(pair(w - 1) <= pair(w));
        }
    }

    #[test]
    fn probe_is_all_or_nothing_and_never_writes() {
        let f = Fixture::new("probe");
        assert!(WhiteLeds::detect(false, AmbientFormat::Rgb9le, &f.0).is_none());
        assert!(WhiteLeds::detect(true, AmbientFormat::AbRgb8, &f.0).is_none());
        assert!(f.detect().is_some());
        let last = f.led(23);
        fs::write(last.join("trigger"), "none [timer]").unwrap();
        assert!(f.detect().is_none());
        fs::write(last.join("trigger"), "[none]").unwrap();
        fs::write(last.join("max_brightness"), "127").unwrap();
        assert!(f.detect().is_none());
        fs::write(last.join("max_brightness"), "255").unwrap();
        f.assert_all(17);
        fs::remove_file(last.join("brightness")).unwrap();
        assert!(f.detect().is_none());
        assert!(!last.join("brightness").exists());
    }

    #[test]
    fn independent_outputs_skip_unchanged_values_and_retry_failures() {
        let f = Fixture::new("retry");
        let mut white = f.detect().unwrap();
        let now = Instant::now();
        let mut frame = AmbientFrame::default();
        frame.px[11] = [1, 2, 3, 255];
        white.take_white(&mut frame, now);
        assert_eq!(frame.px[11], [1, 2, 3, 0]);
        assert_eq!(f.read(21), 0);
        assert_eq!(f.read(22), 255);
        assert_eq!(f.read(23), 255);
        // A read-only descriptor simulates a failed sysfs write.
        white.0[22].file = Some(File::open(f.led(22).join("brightness")).unwrap());
        frame.px[11][3] = 255;
        white.take_white(&mut frame, now);
        assert!(white.ready());
        white.take_white(&mut frame, now);
        assert!(!white.ready());
        assert_eq!(f.read(22), 255);
        assert_eq!(f.read(23), 0);
        white.take_white(&mut frame, now + Duration::from_secs(1));
        assert!(white.ready());
        f.assert_all(0);
    }

    #[test]
    fn native_white_respects_dnd_effects_and_power_and_preserves_rgb_preview() {
        let f = Fixture::new("render");
        let cfg = Config {
            format: AmbientFormat::Rgb9le,
            order: ColorOrder::Bgr,
            ..Config::default()
        };
        let sink = SimSink::default();
        let (tx, _rx) = std::sync::mpsc::channel();
        let mut d = Daemon {
            renderer: Renderer::new(Instant::now(), cfg.initial.clone()),
            cfg,
            api: Server::bind(f.0.join("s"), tx, |m| m).unwrap(),
            sink: Box::new(sink.clone()),
            hardware: true,
            white: f.detect(),
            dark: true,
            last: None,
            out: Default::default(),
            saver: Default::default(),
        };
        let pure = json!({"color":[0,0,0,255], "brightness":1, "transition_ms":0});
        d.handle("ambient.set", &pure).unwrap();
        f.assert_all(0);
        d.handle("ambient.dnd", &json!({"on":false})).unwrap();
        f.assert_all(255);
        assert_eq!(d.status()["native_white"], true);
        assert_eq!(d.status()["output"], "device");
        assert_eq!(sink.last(), vec![0; 72]);
        let preview = [255, 1].repeat(36);
        assert_eq!(
            d.handle("ambient.frame", &json!({})).unwrap(),
            json!(preview)
        );
        d.handle("ambient.dnd", &json!({"on":true})).unwrap();
        f.assert_all(0);
        d.handle("ambient.dnd", &json!({"on":false})).unwrap();
        f.assert_all(255);
        d.handle(
            "ambient.set",
            &json!({"color":[255,0,0,255], "brightness":0.5, "transition_ms":0}),
        )
        .unwrap();
        f.assert_all(64);
        assert_eq!(sink.last(), [0, 0, 0, 0, 128, 0].repeat(12));
        d.handle(
            "ambient.set",
            &json!({"effect":"rainbow", "transition_ms":0}),
        )
        .unwrap();
        f.assert_all(0);
        d.handle("ambient.set", &pure).unwrap();
        f.assert_all(255);
        d.handle("ambient.set", &json!({"on":false, "transition_ms":400}))
            .unwrap();
        d.render(Instant::now() + Duration::from_secs(1));
        f.assert_all(0);
        d.white = None;
        d.handle("ambient.set", &pure).unwrap();
        assert_eq!(d.status()["native_white"], false);
        assert_eq!(sink.last(), preview);
        f.assert_all(0);
    }
}
