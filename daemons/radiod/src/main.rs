//! Single UART owner. The two TCP protocols share only the HCI transport.
mod hci;
mod uart;
mod zigate;

use std::io::{self, Read, Write};
use std::net::{Ipv4Addr, SocketAddrV4, TcpListener, TcpStream};
use std::os::fd::AsRawFd;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

static STOP: AtomicBool = AtomicBool::new(false);
extern "C" fn stop(_: libc::c_int) {
    STOP.store(true, Ordering::Relaxed);
}

#[derive(Clone, Copy)]
struct Access {
    bind: Ipv4Addr,
    network: u32,
    mask: u32,
}

impl Access {
    fn parse(bind: &str, allow: &str) -> Option<Self> {
        let bind: Ipv4Addr = bind.parse().ok()?;
        let (ip, bits) = allow.split_once('/').unwrap_or((allow, "32"));
        let ip: Ipv4Addr = ip.parse().ok()?;
        let bits = bits.parse::<u32>().ok()?;
        if !(8..=32).contains(&bits) {
            return None;
        }
        let mask = u32::MAX << (32 - bits);
        let network = u32::from(ip) & mask;
        let last = Ipv4Addr::from(network | !mask);
        // Keep the entire allowlist inside loopback or RFC 1918 address space.
        if !(bind.is_private() && ip.is_private() && last.is_private()
            || bind.is_loopback() && ip.is_loopback() && last.is_loopback())
            || network != u32::from(ip)
        {
            return None;
        }
        Some(Self {
            bind,
            network,
            mask,
        })
    }

    fn accepts(&self, ip: Ipv4Addr) -> bool {
        u32::from(ip) & self.mask == self.network
    }
}

struct Config {
    access: Access,
    zigbee: bool,
    rcp_port: Option<u16>,
}

impl Config {
    fn parse(args: &[String]) -> Option<Self> {
        let [mode, bind, allow] = args else {
            return None;
        };
        let access = Access::parse(bind, allow)?;
        let (zigbee, rcp_port) = match mode.as_str() {
            "dual" => (true, Some(6639)),
            "zigbee" => (true, None),
            "thread" => (false, Some(6639)),
            "zoh" => (false, Some(6638)),
            _ => return None,
        };
        Some(Self {
            access,
            zigbee,
            rcp_port,
        })
    }
}

#[derive(Default)]
struct Endpoint {
    listener: Option<TcpListener>,
    client: Option<TcpStream>,
}

fn pollfd(fd: Option<&impl AsRawFd>) -> libc::pollfd {
    libc::pollfd {
        fd: fd.map_or(-1, AsRawFd::as_raw_fd),
        events: libc::POLLIN,
        revents: 0,
    }
}

impl Endpoint {
    fn bind(ip: Ipv4Addr, port: Option<u16>) -> io::Result<Self> {
        let Some(port) = port else {
            return Ok(Self::default());
        };
        let listener = TcpListener::bind(SocketAddrV4::new(ip, port))?;
        listener.set_nonblocking(true)?;
        Ok(Self {
            listener: Some(listener),
            client: None,
        })
    }

    fn accept(&mut self, access: Access) -> io::Result<bool> {
        let Some(listener) = &self.listener else {
            return Ok(false);
        };
        let (client, peer) = match listener.accept() {
            Ok(pair) => pair,
            Err(e)
                if matches!(
                    e.kind(),
                    io::ErrorKind::WouldBlock | io::ErrorKind::ConnectionAborted
                ) =>
            {
                return Ok(false)
            }
            Err(e) => return Err(e),
        };
        let std::net::IpAddr::V4(ip) = peer.ip() else {
            return Ok(false);
        };
        if self.client.is_some() || !access.accepts(ip) {
            return Ok(false);
        }
        client.set_nonblocking(false)?;
        client.set_nodelay(true)?;
        // Free the only slot after a power loss or a Wi-Fi disconnect with no FIN.
        socket2::SockRef::from(&client).set_tcp_keepalive(
            &socket2::TcpKeepalive::new()
                .with_time(Duration::from_secs(30))
                .with_interval(Duration::from_secs(5))
                .with_retries(3),
        )?;
        // A slow reader must not stall the other radio.
        client.set_write_timeout(Some(Duration::from_millis(100)))?;
        self.client = Some(client);
        Ok(true)
    }

    fn read(&mut self, buf: &mut [u8]) -> usize {
        let Some(client) = &mut self.client else {
            return 0;
        };
        match client.read(buf) {
            Ok(n) if n != 0 => n,
            _ => {
                self.client = None;
                0
            }
        }
    }

    fn send(&mut self, data: &[u8]) {
        if let Some(client) = &mut self.client {
            if client.write_all(data).is_err() {
                self.client = None;
            }
        }
    }
}

struct Bridge {
    zigbee: Endpoint,
    rcp: Endpoint,
}

impl Bridge {
    fn indication(&mut self, cmd: u16, data: &[u8]) {
        if cmd & 0xff00 == hci::RCP {
            if usize::from(cmd & 0xff) == data.len() {
                self.rcp.send(data);
            } else {
                self.rcp.client = None;
            }
        } else if self.zigbee.client.is_some() {
            if let Some(frame) = zigate::indication(cmd, data) {
                self.zigbee.send(&frame);
            }
        }
    }

    fn run(
        &mut self,
        port: &mut (impl Read + Write + AsRawFd),
        access: Access,
        gateway: &hci::Gateway,
    ) -> io::Result<()> {
        let mut session = zigate::Session::default();
        let mut buf = [0; hci::CHUNK];
        while !STOP.load(Ordering::Relaxed) {
            let mut fds = [
                pollfd(Some(port)),
                pollfd(self.zigbee.listener.as_ref()),
                pollfd(self.rcp.listener.as_ref()),
                pollfd(self.zigbee.client.as_ref()),
                pollfd(self.rcp.client.as_ref()),
            ];
            // SAFETY: all descriptors are live for the duration of poll.
            let n = unsafe { libc::poll(fds.as_mut_ptr(), fds.len() as _, 500) };
            if n < 0 {
                let err = io::Error::last_os_error();
                if err.kind() == io::ErrorKind::Interrupted {
                    continue;
                }
                return Err(err);
            }
            if fds[0].revents != 0 {
                let (cmd, data) = hci::receive(port)?;
                self.indication(cmd, &data);
            }
            if fds[3].revents != 0 {
                let n = self.zigbee.read(&mut buf);
                for byte in &buf[..n] {
                    if self.zigbee.client.is_none() {
                        break;
                    }
                    if let Some((cmd, request)) = session.decode(*byte) {
                        let reply = session.request(
                            gateway,
                            cmd,
                            &request,
                            |code, payload, response| {
                                hci::exchange(port, code, payload, response, |c, d| {
                                    self.indication(c, d)
                                })
                            },
                        )?;
                        self.zigbee.send(&reply);
                    }
                }
            }
            if fds[4].revents != 0 {
                let n = self.rcp.read(&mut buf);
                if n != 0
                    && hci::exchange(port, hci::RCP | n as u16, &buf[..n], None, |c, d| {
                        self.indication(c, d)
                    })?
                    .is_none()
                {
                    self.rcp.client = None;
                }
            }
            if fds[1].revents != 0 && self.zigbee.accept(access)? {
                session = zigate::Session::default();
            }
            if fds[2].revents != 0 {
                self.rcp.accept(access)?;
            }
        }
        Ok(())
    }
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let mut args: Vec<_> = std::env::args().skip(1).collect();
    let check = args.first().is_some_and(|s| s == "--check");
    if check {
        args.remove(0);
    }
    let config = Config::parse(&args).ok_or("usage: ls-radiod [--check] dual|zigbee|thread|zoh BIND_IPV4 ALLOW_IPV4[/PREFIX] (private address or loopback)")?;
    if check {
        return Ok(());
    }
    if !cfg!(target_os = "linux") {
        return Err("run on Orion Linux".into());
    }
    // SAFETY: the handler only stores to a lock-free atomic. Restore termios on exit.
    unsafe {
        libc::signal(libc::SIGTERM, stop as *const () as libc::sighandler_t);
        libc::signal(libc::SIGINT, stop as *const () as libc::sighandler_t);
    }
    let ip = config.access.bind;
    let mut bridge = Bridge {
        zigbee: Endpoint::bind(ip, config.zigbee.then_some(6638))?,
        rcp: Endpoint::bind(ip, config.rcp_port)?,
    };
    let mut uart = uart::Uart::open()?;
    let gateway = hci::Gateway::identify(&mut uart.file)?;
    if config.zigbee && !gateway.formed {
        return Err(
            "no existing Telink coordinator network, refusing to form or replace one".into(),
        );
    }
    eprintln!(
        "{} on {ip}, allowed {}, Zigbee network {}, channel {}",
        args[0], args[2], gateway.formed, gateway.channel
    );
    bridge.run(&mut uart.file, config.access, &gateway)?;
    Ok(())
}

#[cfg(test)]
mod tests;
