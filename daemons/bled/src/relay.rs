//! BLE characteristic fds ⇄ one TCP connection to the local SSH server.
//!
//! BlueZ hands out a `SOCK_SEQPACKET` fd per acquired characteristic: every notification we
//! want to send is one packet written to the notify fd, every write the client makes arrives as
//! one packet on the write fd. A session is one TCP connection to `target`; it belongs to one
//! BLE device and ends when either side closes. Authentication is entirely SSH's: this module
//! only moves bytes to a fixed local address.

use std::fs::File;
use std::io::{self, Read, Write};
use std::net::{Shutdown, TcpStream};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

struct Session {
    id: u64,
    device: String,
    tcp: TcpStream,
    notify_attached: bool,
    /// Our ends of the characteristic sockets (duplicates): shut down with the session so
    /// pumps blocked on them wake up even while BlueZ keeps its ends open.
    chans: Vec<OwnedFd>,
}

impl Session {
    fn close(self) {
        let _ = self.tcp.shutdown(Shutdown::Both);
        for c in &self.chans {
            // SAFETY: valid fd owned by `c`.
            unsafe { libc::shutdown(c.as_raw_fd(), libc::SHUT_RDWR) };
        }
    }
}

pub struct Hub {
    target: String,
    cur: Mutex<Option<Session>>,
    next_id: AtomicU64,
}

/// ATT notification header: opcode + handle.
const ATT_HDR: usize = 3;
/// Longest attribute value (Core spec; BlueZ `sock_io_read` buffer).
const MAX_VALUE: usize = 512;

impl Hub {
    pub fn new(target: &str) -> Arc<Hub> {
        Arc::new(Hub {
            target: target.to_string(),
            cur: Mutex::new(None),
            next_id: AtomicU64::new(1),
        })
    }

    /// The current session for `device`, or a new one (closing a session of another device, or
    /// one that already has a notifier when `for_notify` — a re-subscribe means a new client).
    fn session_for(&self, device: &str, for_notify: bool) -> io::Result<(u64, TcpStream)> {
        let mut cur = self.cur.lock().unwrap();
        let reuse =
            matches!(&*cur, Some(s) if s.device == device && !(for_notify && s.notify_attached));
        if !reuse {
            if let Some(old) = cur.take() {
                log::info!("session {} ({}) replaced", old.id, old.device);
                old.close();
            }
            let tcp = TcpStream::connect(&self.target)?;
            let _ = tcp.set_nodelay(true);
            let id = self.next_id.fetch_add(1, Ordering::Relaxed);
            log::info!("session {id}: {device} → {}", self.target);
            *cur = Some(Session {
                id,
                device: device.to_string(),
                tcp,
                notify_attached: false,
                chans: Vec::new(),
            });
        }
        let s = cur.as_mut().unwrap();
        s.notify_attached |= for_notify;
        Ok((s.id, s.tcp.try_clone()?))
    }

    fn end(&self, id: u64) {
        let mut cur = self.cur.lock().unwrap();
        if cur.as_ref().is_some_and(|s| s.id == id) {
            cur.take().unwrap().close();
            log::info!("session {id} closed");
        }
    }

    /// Ties a characteristic socket to session `id` (shut down at once if it already ended).
    fn attach(&self, id: u64, fd: &OwnedFd) -> io::Result<()> {
        let dup = fd.try_clone()?;
        let mut cur = self.cur.lock().unwrap();
        match cur.as_mut() {
            Some(s) if s.id == id => s.chans.push(dup),
            // SAFETY: valid fd owned by `dup`.
            _ => unsafe {
                libc::shutdown(dup.as_raw_fd(), libc::SHUT_RDWR);
            },
        }
        Ok(())
    }

    #[cfg(test)]
    pub fn has_session(&self) -> bool {
        self.cur.lock().unwrap().is_some()
    }

    /// `AcquireNotify`: returns BlueZ's end; TCP → notifications of at most `mtu - 3` bytes.
    pub fn acquire_notify(self: &Arc<Self>, device: &str, mtu: u16) -> io::Result<OwnedFd> {
        let (ours, theirs) = packet_pair()?;
        let (id, tcp) = self.session_for(device, true)?;
        if let Err(e) = self.attach(id, &ours) {
            self.end(id);
            return Err(e);
        }
        // ≤ 512: a GATT value cannot be longer, and BlueZ reads our packets into a 512-byte
        // buffer, silently dropping the rest of a longer one.
        let chunk = (mtu as usize).saturating_sub(ATT_HDR).clamp(20, MAX_VALUE);
        let hub = self.clone();
        let spawned = std::thread::Builder::new()
            .name(format!("ble-tx-{id}"))
            .spawn(move || {
                if let Err(e) = pump_tcp_to_packets(tcp, File::from(ours), chunk) {
                    log::debug!("session {id} tx: {e}");
                }
                hub.end(id);
            });
        if let Err(e) = spawned {
            self.end(id);
            return Err(e);
        }
        Ok(theirs)
    }

    /// `AcquireWrite`: returns BlueZ's end; each client write → TCP.
    pub fn acquire_write(self: &Arc<Self>, device: &str) -> io::Result<OwnedFd> {
        let (ours, theirs) = packet_pair()?;
        let (id, tcp) = self.session_for(device, false)?;
        if let Err(e) = self.attach(id, &ours) {
            self.end(id);
            return Err(e);
        }
        let hub = self.clone();
        // The client closing its write channel ends the session too (no half-open TCP left).
        let spawned = std::thread::Builder::new()
            .name(format!("ble-rx-{id}"))
            .spawn(move || {
                if let Err(e) = pump_packets_to_tcp(File::from(ours), tcp) {
                    log::debug!("session {id} rx: {e}");
                }
                hub.end(id);
            });
        if let Err(e) = spawned {
            self.end(id);
            return Err(e);
        }
        Ok(theirs)
    }

    /// `WriteValue` (write with response, or BlueZ without an acquired write fd).
    pub fn write(&self, device: &str, data: &[u8]) -> io::Result<()> {
        let (_, mut tcp) = self.session_for(device, false)?;
        tcp.write_all(data)
    }
}

fn pump_tcp_to_packets(mut tcp: TcpStream, mut notify: File, chunk: usize) -> io::Result<()> {
    let mut buf = vec![0u8; chunk];
    loop {
        let mut fds = [
            libc::pollfd {
                fd: tcp.as_raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            },
            // BlueZ never writes here; POLLHUP means the client unsubscribed or disconnected.
            libc::pollfd {
                fd: notify.as_raw_fd(),
                events: 0,
                revents: 0,
            },
        ];
        // SAFETY: two valid pollfd entries.
        let r = unsafe { libc::poll(fds.as_mut_ptr(), 2, -1) };
        if r < 0 {
            let e = io::Error::last_os_error();
            if e.kind() == io::ErrorKind::Interrupted {
                continue;
            }
            return Err(e);
        }
        if fds[1].revents & (libc::POLLHUP | libc::POLLERR | libc::POLLNVAL) != 0 {
            return Ok(());
        }
        if fds[0].revents != 0 {
            let n = tcp.read(&mut buf)?;
            if n == 0 {
                return Ok(());
            }
            notify.write_all(&buf[..n])?; // one packet = one notification
        }
    }
}

fn pump_packets_to_tcp(mut write: File, mut tcp: TcpStream) -> io::Result<()> {
    let mut buf = vec![0u8; 1024];
    loop {
        let n = write.read(&mut buf)?;
        if n == 0 {
            return Ok(());
        }
        tcp.write_all(&buf[..n])?;
    }
}

/// Packet-preserving socket pair: `SOCK_SEQPACKET` as BlueZ expects (datagrams off Linux, for
/// tests only).
fn packet_pair() -> io::Result<(OwnedFd, OwnedFd)> {
    #[cfg(target_os = "linux")]
    let ty = libc::SOCK_SEQPACKET | libc::SOCK_CLOEXEC;
    #[cfg(not(target_os = "linux"))]
    let ty = libc::SOCK_DGRAM;
    let mut fds = [0; 2];
    // SAFETY: socketpair writes two fds into the array on success.
    if unsafe { libc::socketpair(libc::AF_UNIX, ty, 0, fds.as_mut_ptr()) } < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: freshly created, owned by us.
    Ok(unsafe { (OwnedFd::from_raw_fd(fds[0]), OwnedFd::from_raw_fd(fds[1])) })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::TcpListener;
    use std::time::Duration;

    /// Fake sshd: sends a banner, then echoes.
    fn server() -> (String, std::sync::mpsc::Receiver<()>) {
        let l = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = l.local_addr().unwrap().to_string();
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            for c in l.incoming() {
                let mut c = c.unwrap();
                let tx = tx.clone();
                std::thread::spawn(move || {
                    c.write_all(b"SSH-2.0-test\r\n").unwrap();
                    let mut b = [0u8; 256];
                    while let Ok(n) = c.read(&mut b) {
                        if n == 0 || c.write_all(&b[..n]).is_err() {
                            break;
                        }
                    }
                    let _ = tx.send(()); // connection closed
                });
            }
        });
        (addr, rx)
    }

    fn recv(f: &mut File) -> Vec<u8> {
        let mut b = vec![0u8; 600];
        let n = f.read(&mut b).unwrap();
        b.truncate(n);
        b
    }

    #[test]
    fn tunnels_both_ways_in_mtu_chunks() {
        let (addr, _closed) = server();
        let hub = Hub::new(&addr);
        // MTU 23 → 20-byte notifications.
        let mut notify = File::from(hub.acquire_notify("/dev_A", 23).unwrap());
        let mut got = recv(&mut notify);
        assert!(got.len() <= 20);
        while got.len() < 14 {
            got.extend(recv(&mut notify));
        }
        assert_eq!(got, b"SSH-2.0-test\r\n");
        let mut write = File::from(hub.acquire_write("/dev_A").unwrap());
        write.write_all(b"ping").unwrap();
        assert_eq!(recv(&mut notify), b"ping");
        hub.write("/dev_A", b"pong").unwrap();
        assert_eq!(recv(&mut notify), b"pong");
    }

    #[test]
    fn another_device_replaces_the_session() {
        let (addr, closed) = server();
        let hub = Hub::new(&addr);
        let _a = hub.acquire_notify("/dev_A", 185).unwrap();
        let _b = hub.acquire_notify("/dev_B", 185).unwrap();
        closed
            .recv_timeout(Duration::from_secs(2))
            .expect("old TCP session closed");
        assert!(hub.has_session());
    }

    #[test]
    fn ending_a_session_wakes_the_rx_pump() {
        let (addr, closed) = server();
        let hub = Hub::new(&addr);
        // The BLE side keeps its write channel open and silent; the TCP side closes.
        let _w = hub.acquire_write("/dev_A").unwrap();
        let mut n = File::from(hub.acquire_notify("/dev_B", 185).unwrap()); // replaces A
        closed
            .recv_timeout(Duration::from_secs(2))
            .expect("old TCP session closed");
        // A's RX channel was shut down: our end reports EOF to BlueZ's end.
        let mut w = File::from(_w);
        let mut b = [0u8; 8];
        // EOF on Linux SEQPACKET; the macOS test stand-in (DGRAM) reports a reset instead.
        assert!(matches!(w.read(&mut b), Ok(0) | Err(_)));
        let _ = recv(&mut n);
    }
}
