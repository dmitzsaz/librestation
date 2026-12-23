//! `tidal-adapter` — connects the TIDAL Connect receiver (tidal-connect-ng) to mediad.
//!
//! Attaching a controller changes the receiver's behaviour (it then waits for
//! `grantResources`), so the adapter is started only together with the new stack.
//!
//! It also serves the `tidal` music provider of mediad (`music.*`) through
//! the receiver's music commands, when the receiver has them (`getCapabilities`).
//!
//! Usage: `tidal-adapter [--socket /tmp/tisoc-controller] [--forward-app-volume]
//!                       [--duck-control "LS Duck TIDAL Playback Volume"] [--shared-output]`

mod bridge;
mod receiver;
mod spkcon;

use bridge::{Action, Bridge};
use ls_ipc::{services, socket_path, Link, LinkEvent};
use serde_json::Value;
use std::io::{Read, Write};
use std::os::unix::net::UnixStream;
use std::sync::mpsc::{self, RecvTimeoutError, Sender, SyncSender, TrySendError};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

enum Msg {
    TcngUp,
    TcngDown,
    Tcng(Value),
    Mediad(LinkEvent),
}

/// The current receiver connection's output queue and a handle to shut it down.
type Writer = Arc<Mutex<Option<(SyncSender<Vec<u8>>, UnixStream)>>>;

/// Frames queued for the receiver before it counts as stalled.
const TCNG_QUEUE: usize = 64;

fn spkcon_loop(path: String, tx: Sender<Msg>, writer: Writer) {
    let mut backoff = Duration::from_millis(500);
    loop {
        match UnixStream::connect(&path) {
            Ok(s) => {
                log::info!("spkcon: connected to {path}");
                backoff = Duration::from_millis(500);
                // Writes go through a queue to their own thread with a deadline, so a stalled
                // receiver can never block the adapter's event loop; a failed write closes the
                // connection (never another frame after a partial one) and we reconnect.
                let (wtx, wrx) = mpsc::sync_channel::<Vec<u8>>(TCNG_QUEUE);
                match (s.try_clone(), s.try_clone()) {
                    (Ok(mut w), Ok(shut)) => {
                        let _ = w.set_write_timeout(Some(Duration::from_secs(2)));
                        std::thread::spawn(move || {
                            for frame in wrx {
                                if let Err(e) = w.write_all(&frame) {
                                    log::warn!("spkcon write: {e}; reconnecting");
                                    let _ = w.shutdown(std::net::Shutdown::Both);
                                    return;
                                }
                            }
                        });
                        *writer.lock().unwrap() = Some((wtx, shut));
                    }
                    _ => {
                        log::warn!("spkcon: clone socket failed");
                        std::thread::sleep(backoff);
                        continue;
                    }
                }
                let _ = tx.send(Msg::TcngUp);
                let mut dec = spkcon::Decoder::default();
                let mut buf = [0u8; 8192];
                let mut r = s;
                loop {
                    match r.read(&mut buf) {
                        Ok(0) | Err(_) => break,
                        Ok(n) => {
                            dec.feed(&buf[..n], |f| match serde_json::from_slice::<Value>(&f) {
                                Ok(v) => {
                                    let _ = tx.send(Msg::Tcng(v));
                                }
                                Err(e) => log::warn!("spkcon: bad json: {e}"),
                            })
                        }
                    }
                }
                *writer.lock().unwrap() = None;
                log::info!("spkcon: disconnected");
                let _ = tx.send(Msg::TcngDown);
            }
            Err(e) => log::debug!("spkcon: {path}: {e}"),
        }
        std::thread::sleep(backoff);
        backoff = (backoff * 2).min(Duration::from_secs(10));
    }
}

fn send_tcng(writer: &Writer, v: &Value) {
    let Some(frame) = spkcon::encode(v.to_string().as_bytes()) else {
        log::error!("spkcon: packet too large");
        return;
    };
    let w = writer.lock().unwrap();
    match w.as_ref() {
        Some((q, sock)) => match q.try_send(frame) {
            Ok(()) => {}
            Err(TrySendError::Full(_)) => {
                log::warn!("spkcon: receiver stalled ({TCNG_QUEUE} frames queued); reconnecting");
                let _ = sock.shutdown(std::net::Shutdown::Both);
            }
            Err(TrySendError::Disconnected(_)) => log::debug!("spkcon: writer gone, dropping {v}"),
        },
        None => log::debug!("spkcon: not connected, dropping {v}"),
    }
}

fn main() {
    ls_ipc::init_logging("tidal-adapter");
    receiver::serve().expect("bind tidal control socket");
    let args: Vec<String> = std::env::args().collect();
    let arg = |k: &str| {
        args.iter()
            .position(|a| a == k)
            .and_then(|i| args.get(i + 1))
            .cloned()
    };
    let path = arg("--socket").unwrap_or_else(|| "/tmp/tisoc-controller".into());
    let mut bridge = Bridge::new(
        args.iter().any(|a| a == "--forward-app-volume"),
        arg("--duck-control"),
    );
    bridge.shared_output = args.iter().any(|a| a == "--shared-output");

    let (tx, rx) = mpsc::channel();
    let writer: Writer = Arc::new(Mutex::new(None));
    {
        let (tx, w) = (tx.clone(), writer.clone());
        std::thread::spawn(move || spkcon_loop(path, tx, w));
    }
    let mediad = Link::spawn(
        "mediad",
        socket_path(services::MEDIAD),
        vec![],
        tx,
        Msg::Mediad,
    );

    let run = |actions: Vec<Action>, mediad: &Link| {
        for a in actions {
            match a {
                Action::Tcng(v) => send_tcng(&writer, &v),
                Action::Mediad { method, params } => {
                    if let Err(e) = mediad.call(method, params) {
                        log::warn!("mediad {method}: {e}");
                    }
                }
            }
        }
    };
    loop {
        // Wake up for provider deadlines (capability probe, requests at the receiver).
        let timeout = bridge
            .next_deadline()
            .map(|t| t.saturating_duration_since(Instant::now()))
            .unwrap_or(Duration::from_secs(1))
            .min(Duration::from_secs(1));
        let m = match rx.recv_timeout(timeout) {
            Ok(m) => Some(m),
            Err(RecvTimeoutError::Timeout) => None,
            Err(RecvTimeoutError::Disconnected) => break,
        };
        match m {
            Some(Msg::TcngUp) => run(bridge.on_tcng_up(Instant::now()), &mediad),
            Some(Msg::TcngDown) => run(bridge.on_tcng_down(), &mediad),
            Some(Msg::Tcng(v)) => {
                let a = bridge.on_tcng(&v);
                run(a, &mediad);
            }
            Some(Msg::Mediad(LinkEvent::Connected)) => run(bridge.on_mediad_connected(), &mediad),
            Some(Msg::Mediad(LinkEvent::Event(e))) => {
                let a = bridge.on_mediad(&e.event, &e.data, Instant::now());
                run(a, &mediad);
            }
            Some(Msg::Mediad(LinkEvent::Disconnected)) => {
                run(bridge.on_mediad_disconnected(), &mediad)
            }
            None => {}
        }
        run(bridge.tick(Instant::now()), &mediad);
    }
}
