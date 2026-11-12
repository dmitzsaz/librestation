//! Non-blocking socket output: lines go through a bounded queue to a writer thread, so an
//! event loop never blocks on a slow peer and never writes under a shared lock. A peer that
//! falls `QUEUE` lines behind, or whose write stalls past the timeout, is disconnected
//! (`shutdown`, which also ends the reader side) — a partial line is never followed by
//! another message on the same connection.

use std::io::Write;
use std::os::unix::net::UnixStream;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{sync_channel, SyncSender, TrySendError};
use std::sync::Arc;
use std::thread::JoinHandle;
use std::time::Duration;

const QUEUE: usize = 256;

pub struct Outbox {
    tx: Option<SyncSender<Vec<u8>>>,
    sock: UnixStream,
    dead: Arc<AtomicBool>,
    writer: Option<JoinHandle<()>>,
}

impl Outbox {
    pub fn new(sock: &UnixStream, name: String, timeout: Duration) -> std::io::Result<Outbox> {
        let mut w = sock.try_clone()?;
        w.set_write_timeout(Some(timeout))?;
        let shut = sock.try_clone()?;
        let dead = Arc::new(AtomicBool::new(false));
        let (tx, rx) = sync_channel::<Vec<u8>>(QUEUE);
        let d = dead.clone();
        let writer = std::thread::Builder::new().name(name).spawn(move || {
            for line in rx {
                if let Err(e) = w.write_all(&line) {
                    log::warn!("ipc: write failed ({e}), closing connection");
                    d.store(true, Ordering::SeqCst);
                    let _ = w.shutdown(std::net::Shutdown::Both);
                    return;
                }
            }
        })?;
        Ok(Outbox {
            tx: Some(tx),
            sock: shut,
            dead,
            writer: Some(writer),
        })
    }

    /// Queues one line without blocking. `false` = the connection is dead or too far behind
    /// (it is shut down).
    pub fn send(&self, line: Vec<u8>) -> bool {
        if self.dead.load(Ordering::SeqCst) {
            return false;
        }
        match self.tx.as_ref().map(|tx| tx.try_send(line)) {
            Some(Ok(())) => true,
            Some(Err(TrySendError::Full(_))) => {
                log::warn!("ipc: peer too slow ({QUEUE} lines queued), closing connection");
                self.kill();
                false
            }
            _ => {
                self.kill();
                false
            }
        }
    }

    pub fn is_dead(&self) -> bool {
        self.dead.load(Ordering::SeqCst)
    }

    pub fn kill(&self) {
        self.dead.store(true, Ordering::SeqCst);
        let _ = self.sock.shutdown(std::net::Shutdown::Both);
    }

    /// Lets the writer flush what is queued (bounded by its write timeout), then closes.
    pub fn close(&mut self) {
        self.tx = None;
        if let Some(w) = self.writer.take() {
            let _ = w.join();
        }
        let _ = self.sock.shutdown(std::net::Shutdown::Both);
    }
}

impl Drop for Outbox {
    fn drop(&mut self) {
        self.close();
    }
}
