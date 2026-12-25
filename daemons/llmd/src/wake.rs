//! Wake processing lives off the main loop, including while a session connects.
use crate::{audio, Msg, WakeCfg};
use ls_ipc::voice::WakeWord;
use ls_wake::dual::{Detector, Scores};
use serde::Serialize;
use std::sync::{
    atomic::{AtomicBool, Ordering},
    mpsc, Arc, Mutex,
};
use std::time::{Duration, Instant};

#[cfg(feature = "wake-samples")]
mod samples;

#[derive(Default, Serialize)]
pub struct Status {
    word: WakeWord,
    dual: bool,
    verifier: bool,
    overlap_verifier: bool,
    dropped: u64,
    hits: u64,
    last_omni: f32,
    last_bnr: f32,
    last_playback: bool,
    last_paired_wake: bool,
    last_word_logit: Option<f32>,
    last_overlap_logit: Option<f32>,
}

#[derive(Default, Clone)]
pub struct Monitor {
    pub custom_label: String,
    pub status: Arc<Mutex<Status>>,
    pub speaking: Arc<AtomicBool>,
    #[cfg(feature = "wake-samples")]
    pub samples: samples::Monitor,
}

#[derive(Default)]
struct Peak {
    scores: Scores,
    playback: bool,
    speaking: bool,
    word_logit: Option<f32>,
    overlap_logit: Option<f32>,
    low_contrast: bool,
}

/// The stronger plane decides, then the weaker one.
fn rank(s: Scores) -> (f32, f32) {
    (s.omni.max(s.bnr), s.omni.min(s.bnr))
}

pub fn start(
    w: &WakeCfg,
    tap: &mut audio::Tap,
    mic_rate: u32,
    tx: mpsc::Sender<Msg>,
    monitor: &mut Monitor,
) {
    let mut dets = Vec::new();
    for m in &w.models {
        match Detector::load(std::path::Path::new(m), tap.dual, w.cutoff, w.refractory_ms) {
            Ok(mut d) => {
                d.set_playback_cutoff(w.playback_cutoff);
                d.set_paired_cutoff(w.paired_cutoff);
                d.set_quiet_paired_cutoff(w.quiet_paired_cutoff);
                d.set_background_margin_db(w.background_margin_db);
                log::info!(
                    "wake word «{}» (cutoff {}, dual requested {}, music {:?}, paired {:?}, quiet {:?}, background {} dB, verifier {}, overlap {})",
                    d.word(),
                    d.cutoff(),
                    tap.dual,
                    w.playback_cutoff,
                    w.paired_cutoff,
                    w.quiet_paired_cutoff,
                    w.background_margin_db,
                    d.has_verifier(),
                    d.has_overlap_verifier()
                );
                dets.push((d, Peak::default()));
            }
            Err(e) => log::error!("wake word: {e}"),
        }
    }
    if dets.is_empty() && !tap.dual {
        return;
    }
    monitor.custom_label = dets
        .iter()
        .map(|(d, _)| d.word())
        .collect::<Vec<_>>()
        .join(", ");
    let monitor = monitor.clone();
    let refractory = Duration::from_millis(w.refractory_ms);
    let verifier = dets.iter().any(|(d, _)| d.has_verifier());
    let overlap_verifier = dets.iter().any(|(d, _)| d.has_overlap_verifier());
    *monitor.status.lock().unwrap() = Status {
        verifier,
        overlap_verifier,
        ..Default::default()
    };
    #[cfg(feature = "wake-samples")]
    let mut recorder = if tap.dual && mic_rate == 16_000 && dets.len() == 1 {
        tap.in_conversation = monitor.samples.busy.clone();
        samples::Recorder::start(monitor.samples.clone(), dets[0].0.word())
    } else {
        None
    };
    let (wtx, wrx) = mpsc::sync_channel::<audio::WakeInput>(250);
    let worker = move || {
        let mut down = audio::Decimate::new(48_000, 16_000);
        let mut last_report = Instant::now();
        let mut fired = false;
        let mut lost = 0;
        let mut muted = false;
        let mut word = WakeWord::Custom;
        let mut last_native: Option<Instant> = None;
        for input in wrx {
            let (dropped, block, at) = (input.dropped, input.block, input.at);
            let gap = block.omni.is_empty();
            if gap || block.muted != muted || dropped != lost || word != block.wake.word {
                word = block.wake.word;
                last_native = None;
                #[cfg(feature = "wake-samples")]
                if let Some(r) = &mut recorder {
                    r.reset();
                }
                for (d, peak) in &mut dets {
                    if let Err(e) = d.reset() {
                        log::error!("wake reset: {e}");
                    }
                    *peak = Peak::default();
                }
                down = audio::Decimate::new(48_000, 16_000);
                if dropped != lost {
                    log::warn!(
                        "wake word fell behind: {} audio blocks dropped",
                        dropped - lost
                    );
                    lost = dropped;
                }
                muted = block.muted;
                *monitor.status.lock().unwrap() = Status {
                    word,
                    dropped,
                    verifier: if word == WakeWord::Custom {
                        verifier
                    } else {
                        word == WakeWord::Alisa
                    },
                    overlap_verifier: word == WakeWord::Custom && overlap_verifier,
                    ..Default::default()
                };
                if gap {
                    continue;
                }
            }
            if muted {
                continue;
            }
            let speaking = monitor.speaking.load(Ordering::Relaxed);
            let dual = !block.bnr.is_empty();
            monitor.status.lock().unwrap().dual = dual;
            if word != WakeWord::Custom {
                // Firmware emits decisions, not probabilities. Suppress the
                // station's own speech; music still uses the normal VQE.
                if block.wake.confirmed
                    && !speaking
                    && last_native.is_none_or(|t| t.elapsed() >= refractory)
                {
                    last_native = Some(Instant::now());
                    let mut status = monitor.status.lock().unwrap();
                    status.hits += 1;
                    status.last_playback = block.playback;
                    drop(status);
                    if tx
                        .send(Msg::Wake {
                            word: word.id().to_owned(),
                            probability: None,
                            heard: None,
                        })
                        .is_err()
                    {
                        return;
                    }
                }
                continue;
            }
            let pcm16 = if mic_rate == 48_000 {
                let mut o = Vec::with_capacity(block.omni.len() / 3);
                down.push(&block.omni, &mut o);
                o
            } else {
                block.omni
            };
            for (d, peak) in &mut dets {
                match d.feed(&pcm16, &block.bnr, block.playback, speaking) {
                    Ok((score, hit)) => {
                        #[cfg(feature = "wake-samples")]
                        if let Some(r) = &mut recorder {
                            r.feed(
                                &pcm16,
                                &block.bnr,
                                speaking || input.in_conversation,
                                samples::Decision {
                                    score,
                                    playback: block.playback,
                                    accepted: hit.is_some(),
                                    background: d.background_rejected(),
                                },
                            );
                        }
                        // Keep the actual pair and playback mode at the peak.
                        if (rank(score), d.verification(), d.overlap_logit())
                            > (rank(peak.scores), peak.word_logit, peak.overlap_logit)
                        {
                            *peak = Peak {
                                scores: score,
                                playback: block.playback,
                                speaking,
                                word_logit: d.verification(),
                                overlap_logit: d.overlap_logit(),
                                low_contrast: d.background_rejected(),
                            };
                        }
                        if let Some(hit) = hit {
                            fired = true;
                            let mut st = monitor.status.lock().unwrap();
                            st.hits += 1;
                            st.last_omni = score.omni;
                            st.last_bnr = score.bnr;
                            st.last_playback = block.playback;
                            st.last_paired_wake = hit.probability <= d.cutoff();
                            st.last_word_logit = d.verification();
                            st.last_overlap_logit = d.overlap_logit();
                            drop(st);
                            log::info!(
                                "wake accepted omni={:.3} bnr={:.3} playback={} speaking={} word_logit={:.2?} overlap_logit={:.2?}",
                                score.omni,
                                score.bnr,
                                block.playback,
                                speaking,
                                d.verification(),
                                d.overlap_logit()
                            );
                            if tx
                                .send(Msg::Wake {
                                    word: hit.word,
                                    probability: Some(hit.probability),
                                    heard: Some(at),
                                })
                                .is_err()
                            {
                                return;
                            }
                        }
                    }
                    Err(e) => log::error!("wake word: {e}"),
                }
            }
            if last_report.elapsed() >= Duration::from_secs(1) {
                last_report = Instant::now();
                for (d, peak) in &mut dets {
                    let report_at = if d.has_verifier() { 0.1 } else { 0.5 };
                    if !fired && peak.scores.omni.max(peak.scores.bnr) >= report_at {
                        log::info!(
                            "wake word «{}» near miss omni={:.3} bnr={:.3} playback={} speaking={} word_logit={:.2?} overlap_logit={:.2?} low_contrast={}",
                            d.word(),
                            peak.scores.omni,
                            peak.scores.bnr,
                            peak.playback,
                            peak.speaking,
                            peak.word_logit,
                            peak.overlap_logit,
                            peak.low_contrast
                        );
                    }
                    *peak = Peak::default();
                }
                fired = false;
            }
        }
    };
    match std::thread::Builder::new()
        .name("wakeword".into())
        .spawn(worker)
    {
        Ok(_) => tap.wake = Some(wtx),
        Err(e) => log::error!("wake word thread: {e}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ls_ipc::voice::{Block, Wake};

    #[test]
    fn native_wake_respects_mute_and_refractory_and_switches_without_restart() {
        let cfg = WakeCfg {
            models: vec![],
            refractory_ms: 60_000,
            ..Default::default()
        };
        let mut tap = audio::Tap {
            dual: true,
            ..Default::default()
        };
        let (tx, rx) = mpsc::channel();
        let mut monitor = Monitor::default();
        start(&cfg, &mut tap, 16000, tx, &mut monitor);
        let send = |word, confirmed, muted| {
            let block = Block {
                wake: Wake { word, confirmed },
                muted,
                ..Block::mono(vec![0; 512])
            };
            tap.wake
                .as_ref()
                .unwrap()
                .send(audio::WakeInput {
                    block,
                    dropped: 0,
                    at: Instant::now(),
                    #[cfg(feature = "wake-samples")]
                    in_conversation: false,
                })
                .unwrap();
        };
        send(WakeWord::Yandex, true, true);
        send(WakeWord::Yandex, false, false);
        send(WakeWord::Alisa, true, false);
        send(WakeWord::Alisa, true, false);
        send(WakeWord::Yasmina, true, false);
        for expected in ["alisa", "yasmina"] {
            assert!(
                matches!(rx.recv_timeout(Duration::from_secs(2)), Ok(Msg::Wake { word, probability: None, heard: None }) if word == expected)
            );
        }
    }
}
