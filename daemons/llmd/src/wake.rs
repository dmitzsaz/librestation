//! Wake processing lives off the main loop, including while a session connects.
use crate::{audio, debug, Msg, WakeCfg};
use ls_ipc::voice::Block;
use ls_wake::dual::{Detector, Scores};
use serde::Serialize;
use std::sync::{
    atomic::{AtomicBool, Ordering},
    mpsc, Arc, Mutex,
};
use std::time::{Duration, Instant};

#[derive(Default, Serialize)]
pub struct Status {
    dual: bool,
    dropped: u64,
    hits: u64,
    last_omni: f32,
    last_bnr: f32,
    last_playback: bool,
    last_paired_wake: bool,
}

#[derive(Default, Clone)]
pub struct Monitor {
    pub status: Arc<Mutex<Status>>,
    pub speaking: Arc<AtomicBool>,
}

#[derive(Default)]
struct Peak {
    scores: Scores,
    playback: bool,
    speaking: bool,
}

pub fn start(
    w: &WakeCfg,
    tap: &mut audio::Tap,
    mic_rate: u32,
    tx: mpsc::Sender<Msg>,
    monitor: Monitor,
) {
    let mut dets = Vec::new();
    for m in &w.models {
        match Detector::load(std::path::Path::new(m), tap.dual, w.cutoff, w.refractory_ms) {
            Ok(mut d) => {
                d.set_playback_cutoff(w.playback_cutoff);
                d.set_paired_cutoff(w.paired_cutoff);
                log::info!(
                    "wake word «{}» (cutoff {}, dual requested {}, music {:?}, paired {:?})",
                    d.word(),
                    d.cutoff(),
                    tap.dual,
                    w.playback_cutoff,
                    w.paired_cutoff
                );
                dets.push((d, Peak::default()));
            }
            Err(e) => log::error!("wake word: {e}"),
        }
    }
    if dets.is_empty() {
        return;
    }
    let (wtx, wrx) = mpsc::sync_channel::<(u64, Block)>(250);
    let dbg = tap.debug.clone();
    let worker = move || {
        let mut down = audio::Down3::default();
        let mut last_report = Instant::now();
        let mut fired = false;
        let mut lost = 0;
        let mut muted = false;
        for (dropped, block) in wrx {
            let gap = block.omni.is_empty();
            if gap || block.muted != muted || dropped != lost {
                for (d, peak) in &mut dets {
                    if let Err(e) = d.reset() {
                        log::error!("wake reset: {e}");
                    }
                    *peak = Peak::default();
                }
                down = audio::Down3::default();
                if dropped != lost {
                    log::warn!(
                        "wake word fell behind: {} audio blocks dropped",
                        dropped - lost
                    );
                    lost = dropped;
                }
                muted = block.muted;
                *monitor.status.lock().unwrap() = Status {
                    dropped,
                    ..Default::default()
                };
                if gap {
                    continue;
                }
            }
            if muted {
                continue;
            }
            let pcm16 = if mic_rate == 48_000 {
                let mut o = Vec::with_capacity(block.omni.len() / 3);
                down.push(&block.omni, &mut o);
                o
            } else {
                block.omni
            };
            if let Some(d) = &dbg {
                d.write(debug::Stream::Wake, &pcm16);
            }
            let speaking = monitor.speaking.load(Ordering::Relaxed);
            let dual = !block.bnr.is_empty();
            monitor.status.lock().unwrap().dual = dual;
            for (d, peak) in &mut dets {
                match d.feed(&pcm16, &block.bnr, block.playback, speaking) {
                    Ok((score, hit)) => {
                        // Keep the actual pair and playback mode at the peak.
                        let rank = |s: Scores| (s.omni.max(s.bnr), s.omni.min(s.bnr));
                        if rank(score) > rank(peak.scores) {
                            *peak = Peak {
                                scores: score,
                                playback: block.playback,
                                speaking,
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
                            drop(st);
                            log::info!(
                                "wake accepted omni={:.3} bnr={:.3} playback={} speaking={}",
                                score.omni,
                                score.bnr,
                                block.playback,
                                speaking
                            );
                            if tx.send(Msg::Wake(hit)).is_err() {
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
                    if !fired && peak.scores.omni.max(peak.scores.bnr) >= 0.5 {
                        log::info!(
                            "wake word «{}» near miss omni={:.3} bnr={:.3} playback={} speaking={}",
                            d.word(),
                            peak.scores.omni,
                            peak.scores.bnr,
                            peak.playback,
                            peak.speaking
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
