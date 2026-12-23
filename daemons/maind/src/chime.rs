//! The station must ring even when the assistant is offline.
use ls_hal::playback::{rms, Player, Sink};
use std::time::{Duration, Instant};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ChimeSource {
    Alarm,
    Timer,
}

pub struct Chime {
    pub source: ChimeSource,
    next: Instant,
    pulse: u32,
    player: Player,
    pcm: Vec<i16>,
}

impl Chime {
    const RATE: u32 = 48_000;

    pub fn new(sink: Sink, source: ChimeSource) -> Result<Self, String> {
        let (amplitude, decay) = match source {
            ChimeSource::Timer => (7000., 0.055),
            ChimeSource::Alarm => (15800., 0.115),
        };
        let mut pcm = Vec::with_capacity((3 * Self::RATE / 5) as usize);
        // Three short notes with a soft attack and decay, distinct from the wake sound.
        for hz in [880.0, 1174.66, 880.0] {
            for i in 0..Self::RATE / 5 {
                let t = i as f32 / Self::RATE as f32;
                let envelope =
                    (t / 0.006).min(1.0) * (-t / decay).exp() * ((0.2 - t) / 0.02).min(1.0);
                pcm.push((amplitude * envelope * (std::f32::consts::TAU * hz * t).sin()) as i16);
            }
        }
        Ok(Self {
            source,
            next: Instant::now(),
            pulse: 0,
            player: Player::start(&sink, Self::RATE)?,
            pcm,
        })
    }

    fn next_pulse(&mut self, now: Instant, talking: bool) -> Option<Vec<i16>> {
        if now < self.next {
            return None;
        }
        let mut pcm = self.pcm.clone();
        if self.source == ChimeSource::Alarm {
            // Start near the old peak, reach full strength on the fifth burst.
            // Attenuate only this burst so a failed voice command can't silence the alarm.
            let ramp = 0.45 + 0.55 * self.pulse.min(4) as f32 / 4.;
            let gain = if talking { ramp * 0.25 } else { ramp };
            for sample in &mut pcm {
                *sample = (*sample as f32 * gain).round() as i16;
            }
            self.next = now + Duration::from_secs(3);
        } else {
            self.next = now + Duration::from_secs(4);
        }
        self.pulse += 1;
        Some(pcm)
    }

    pub fn tick(&mut self, now: Instant, talking: bool, master: Option<u8>) {
        if let Some(pcm) = self.next_pulse(now, talking) {
            if self.source == ChimeSource::Alarm && matches!(self.pulse, 1 | 5) {
                let db = 20. * (rms(&pcm) / 32768.).log10();
                log::info!(
                    "Alarm: pulse={} master={master:?} signal_dbfs={db:.1} ducked={talking}",
                    self.pulse
                );
            }
            self.player.enqueue(pcm);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn alarm_ramps_with_bounded_peaks_and_recovers_after_voice() {
        let mut timer = Chime::new(Sink::Null, ChimeSource::Timer).unwrap();
        let mut alarm = Chime::new(Sink::Null, ChimeSource::Alarm).unwrap();
        let now = Instant::now();
        let original = timer.next_pulse(now, false).unwrap();
        assert_eq!(original.len(), 28800);
        assert!((1690.0..1720.0).contains(&rms(&original)));
        assert!(timer
            .next_pulse(now + Duration::from_secs(3), false)
            .is_none());
        assert_eq!(
            timer
                .next_pulse(now + Duration::from_secs(4), true)
                .unwrap(),
            original
        );

        let mut last = rms(&original);
        for i in 0..=4 {
            let at = now + Duration::from_secs(3 * i);
            let pulse = alarm.next_pulse(at, false).unwrap();
            assert!(alarm
                .next_pulse(at + Duration::from_millis(2999), false)
                .is_none());
            assert!(pulse.iter().all(|v| v.unsigned_abs() < 16384));
            assert!(rms(&pulse) > last);
            last = rms(&pulse);
        }
        let db = 20. * (last / rms(&original)).log10();
        assert!((10.0..11.0).contains(&db));
        let quieter = alarm
            .next_pulse(now + Duration::from_secs(15), true)
            .unwrap();
        assert!((rms(&quieter) / last - 0.25).abs() < 0.001);
        let resumed = alarm
            .next_pulse(now + Duration::from_secs(18), false)
            .unwrap();
        assert_eq!(rms(&resumed), last);
    }
}
