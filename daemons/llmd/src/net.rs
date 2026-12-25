//! Outbound connections for the assistant: one HTTPS agent and the control WebSocket.
//!
//! OpenAI decides whether a region is served from the client address, so both can go
//! through a proxy (`socks5://user:pass@host:port`, `http://host:port`). Connections are
//! IPv4 only: an IPv6 prefix is more often geolocated to the wrong country, and the media
//! servers are IPv4 anyway.

use std::io::{Read, Write};
use std::net::{SocketAddr, TcpStream, ToSocketAddrs};
use std::time::Duration;
use tungstenite::client::IntoClientRequest;
use tungstenite::stream::MaybeTlsStream;
use tungstenite::WebSocket;

pub type Ws = WebSocket<MaybeTlsStream<TcpStream>>;

/// A random (v4) UUID.
pub fn uuid() -> String {
    let mut b = [0u8; 16];
    // Unlike /dev/urandom it needs no file descriptor, and it cannot fail for so few bytes.
    unsafe { libc::getentropy(b.as_mut_ptr().cast(), b.len()) };
    b[6] = (b[6] & 0x0f) | 0x40;
    b[8] = (b[8] & 0x3f) | 0x80;
    let h: String = b.iter().map(|x| format!("{x:02x}")).collect();
    format!(
        "{}-{}-{}-{}-{}",
        &h[..8],
        &h[8..12],
        &h[12..16],
        &h[16..20],
        &h[20..]
    )
}

/// HTTPS agent for API calls. Statuses are returned, not turned into errors.
pub fn agent(proxy: Option<&str>, timeout: Duration) -> Result<ureq::Agent, String> {
    let mut b = ureq::Agent::config_builder()
        .timeout_global(Some(timeout))
        .http_status_as_error(false)
        .ip_family(ureq::config::IpFamily::Ipv4Only)
        .user_agent("librestation-llmd/0.1");
    if let Some(p) = proxy.filter(|p| !p.is_empty()) {
        b = b.proxy(Some(
            ureq::Proxy::new(p).map_err(|_| "invalid proxy configuration".to_string())?,
        ));
    }
    Ok(b.build().into())
}

/// Opens a `wss://` WebSocket with extra headers, through the proxy if one is set.
pub fn websocket(url: &str, headers: &[(&str, String)], proxy: Option<&str>) -> Result<Ws, String> {
    let mut req = url.into_client_request().map_err(|e| e.to_string())?;
    for (k, v) in headers {
        let name =
            tungstenite::http::HeaderName::from_bytes(k.as_bytes()).map_err(|e| e.to_string())?;
        req.headers_mut()
            .insert(name, v.parse().map_err(|_| format!("bad header {k}"))?);
    }
    let host = req.uri().host().ok_or("no host")?.to_string();
    let port = req.uri().port_u16().unwrap_or(443);
    let tcp = match proxy.filter(|p| !p.is_empty()) {
        Some(p) => connect_proxy(p, &host, port)?,
        None => connect_v4(&host, port)?,
    };
    tcp.set_nodelay(true).ok();
    tcp.set_read_timeout(Some(Duration::from_secs(15))).ok();
    tcp.set_write_timeout(Some(Duration::from_secs(10))).ok();
    let (ws, _) =
        tungstenite::client_tls_with_config(req, tcp, None, None).map_err(|e| match e {
            tungstenite::HandshakeError::Failure(tungstenite::Error::Http(r)) => {
                format!("HTTP {}", r.status())
            }
            e => e.to_string(),
        })?;
    Ok(ws)
}

/// The TCP stream under a WebSocket (for timeouts).
pub fn ws_tcp(ws: &Ws) -> &TcpStream {
    match ws.get_ref() {
        MaybeTlsStream::Plain(s) => s,
        MaybeTlsStream::Rustls(s) => s.get_ref(),
        _ => unreachable!("only plain and rustls streams are built"),
    }
}

fn connect_v4(host: &str, port: u16) -> Result<TcpStream, String> {
    let addrs: Vec<SocketAddr> = (host, port)
        .to_socket_addrs()
        .map_err(|e| format!("{host}: {e}"))?
        .filter(|a| a.is_ipv4())
        .collect();
    let mut last = format!("{host}: no IPv4 address");
    for a in addrs {
        match TcpStream::connect_timeout(&a, Duration::from_secs(10)) {
            Ok(s) => return Ok(s),
            Err(e) => last = format!("{a}: {e}"),
        }
    }
    Err(last)
}

struct ProxyUrl {
    scheme: String,
    host: String,
    port: u16,
    user: Option<(String, String)>,
}

fn parse_proxy(url: &str) -> Result<ProxyUrl, String> {
    let (scheme, _) = url.split_once("://").ok_or("proxy: need scheme://")?;
    let p = ureq::Proxy::new(url).map_err(|_| "invalid proxy configuration")?;
    Ok(ProxyUrl {
        scheme: scheme.to_ascii_lowercase(),
        host: p.host().into(),
        // Proxy::port() would fill in a default.
        port: p.uri().port_u16().ok_or("proxy: need host:port")?,
        user: p
            .username()
            .map(|u| (u.into(), p.password().unwrap_or("").into())),
    })
}

/// SOCKS5 greeting and username/password login on a fresh connection to the proxy.
fn socks5_login(s: &mut TcpStream, p: &ProxyUrl) -> Result<(), String> {
    let io = |e: std::io::Error| format!("proxy: {e}");
    let auth = if p.user.is_some() { 2u8 } else { 0 };
    s.write_all(&[5, 1, auth]).map_err(io)?;
    let mut r = [0u8; 2];
    s.read_exact(&mut r).map_err(io)?;
    if r[1] != auth {
        return Err("proxy: SOCKS5 auth method refused".into());
    }
    if let Some((u, pw)) = &p.user {
        let mut m = vec![1, u.len() as u8];
        m.extend(u.as_bytes());
        m.push(pw.len() as u8);
        m.extend(pw.as_bytes());
        s.write_all(&m).map_err(io)?;
        s.read_exact(&mut r).map_err(io)?;
        if r[1] != 0 {
            return Err("proxy: SOCKS5 login rejected".into());
        }
    }
    Ok(())
}

/// Reads the BND.ADDR/BND.PORT part of a SOCKS5 reply whose 4-byte head is `h`.
fn socks5_bound(s: &mut TcpStream, h: [u8; 4]) -> Result<SocketAddr, String> {
    let io = |e: std::io::Error| format!("proxy: {e}");
    match h[3] {
        1 => {
            let mut a = [0u8; 6];
            s.read_exact(&mut a).map_err(io)?;
            Ok(SocketAddr::from((
                [a[0], a[1], a[2], a[3]],
                u16::from_be_bytes([a[4], a[5]]),
            )))
        }
        4 => {
            let mut a = [0u8; 18];
            s.read_exact(&mut a).map_err(io)?;
            let ip = std::net::Ipv6Addr::from(<[u8; 16]>::try_from(&a[..16]).unwrap());
            let port = u16::from_be_bytes([a[16], a[17]]);
            Ok(match ip.to_ipv4_mapped() {
                Some(v4) => SocketAddr::from((v4, port)),
                None => SocketAddr::from((ip, port)),
            })
        }
        3 => {
            let mut l = [0u8; 1];
            s.read_exact(&mut l).map_err(io)?;
            let mut n = vec![0u8; l[0] as usize + 2];
            s.read_exact(&mut n).map_err(io)?;
            let host = String::from_utf8_lossy(&n[..l[0] as usize]).into_owned();
            let port = u16::from_be_bytes([n[l[0] as usize], n[l[0] as usize + 1]]);
            (host.as_str(), port)
                .to_socket_addrs()
                .map_err(io)?
                .find(SocketAddr::is_ipv4)
                .ok_or_else(|| format!("proxy: cannot resolve {host}"))
        }
        _ => Err("proxy: bad SOCKS5 reply".into()),
    }
}

/// A SOCKS5 UDP association: datagrams to `relay`, each wrapped in a SOCKS5 UDP header. It
/// lives as long as the control connection, which is kept here for the whole call.
pub struct UdpRelay {
    _control: TcpStream,
    pub relay: SocketAddr,
}

/// Opens a UDP association through a SOCKS5 proxy and the UDP socket that talks to it. The
/// socket is bound to the address this host reaches the proxy from (on a Tailscale/VPN path the
/// proxy only accepts the tunnel address as the source).
pub fn udp_relay(proxy: &str) -> Result<(std::net::UdpSocket, UdpRelay), String> {
    let p = parse_proxy(proxy)?;
    if !matches!(p.scheme.as_str(), "socks5" | "socks5h") {
        return Err(format!("{} proxy has no UDP", p.scheme));
    }
    let mut s = connect_v4(&p.host, p.port).map_err(|e| format!("proxy {e}"))?;
    s.set_read_timeout(Some(Duration::from_secs(15))).ok();
    socks5_login(&mut s, &p)?;
    let local_ip = s.local_addr().map_err(|e| e.to_string())?.ip();
    let udp =
        std::net::UdpSocket::bind(SocketAddr::new(local_ip, 0)).map_err(|e| format!("udp: {e}"))?;
    let local = udp.local_addr().map_err(|e| e.to_string())?;
    let mut m = vec![5, 3, 0, 1];
    match local.ip() {
        std::net::IpAddr::V4(v4) => m.extend(v4.octets()),
        std::net::IpAddr::V6(_) => m.extend([0, 0, 0, 0]),
    }
    m.extend(local.port().to_be_bytes());
    s.write_all(&m).map_err(|e| format!("proxy: {e}"))?;
    let mut h = [0u8; 4];
    s.read_exact(&mut h).map_err(|e| format!("proxy: {e}"))?;
    if h[1] != 0 {
        return Err(format!("proxy: UDP ASSOCIATE refused (code {})", h[1]));
    }
    let mut relay = socks5_bound(&mut s, h)?;
    if relay.ip().is_unspecified() {
        relay.set_ip(s.peer_addr().map_err(|e| e.to_string())?.ip());
    }
    if !relay.is_ipv4() {
        return Err("proxy: the UDP relay is IPv6 only".into());
    }
    s.set_read_timeout(None).ok();
    Ok((udp, UdpRelay { _control: s, relay }))
}

/// `payload` for `dest`, with the SOCKS5 UDP request header in front.
pub fn udp_wrap(dest: SocketAddr, payload: &[u8]) -> Vec<u8> {
    let mut v = Vec::with_capacity(payload.len() + 22);
    v.extend([0, 0, 0]);
    match dest {
        SocketAddr::V4(a) => {
            v.push(1);
            v.extend(a.ip().octets());
        }
        SocketAddr::V6(a) => {
            v.push(4);
            v.extend(a.ip().octets());
        }
    }
    v.extend(dest.port().to_be_bytes());
    v.extend(payload);
    v
}

/// A datagram from the relay → (original sender, offset of the payload). Fragments and
/// malformed headers → None.
pub fn udp_unwrap(d: &[u8]) -> Option<(SocketAddr, usize)> {
    if d.len() < 4 || d[2] != 0 {
        return None;
    }
    match d[3] {
        1 if d.len() >= 10 => Some((
            SocketAddr::from(([d[4], d[5], d[6], d[7]], u16::from_be_bytes([d[8], d[9]]))),
            10,
        )),
        4 if d.len() >= 22 => {
            let ip = std::net::Ipv6Addr::from(<[u8; 16]>::try_from(&d[4..20]).ok()?);
            let port = u16::from_be_bytes([d[20], d[21]]);
            let addr = match ip.to_ipv4_mapped() {
                Some(v4) => SocketAddr::from((v4, port)),
                None => SocketAddr::from((ip, port)),
            };
            Some((addr, 22))
        }
        _ => None,
    }
}

/// A TCP stream to `host:port` through the proxy (SOCKS5 with remote DNS, or HTTP CONNECT).
fn connect_proxy(proxy: &str, host: &str, port: u16) -> Result<TcpStream, String> {
    let p = parse_proxy(proxy)?;
    let mut s = connect_v4(&p.host, p.port).map_err(|e| format!("proxy {e}"))?;
    s.set_read_timeout(Some(Duration::from_secs(15))).ok();
    let io = |e: std::io::Error| format!("proxy: {e}");
    match p.scheme.as_str() {
        "socks5" | "socks5h" => {
            socks5_login(&mut s, &p)?;
            let mut m = vec![5, 1, 0, 3, host.len() as u8];
            m.extend(host.as_bytes());
            m.extend(port.to_be_bytes());
            s.write_all(&m).map_err(io)?;
            let mut h = [0u8; 4];
            s.read_exact(&mut h).map_err(io)?;
            if h[1] != 0 {
                return Err(format!("proxy: SOCKS5 connect failed (code {})", h[1]));
            }
            let skip = match h[3] {
                1 => 4,
                4 => 16,
                3 => {
                    let mut l = [0u8; 1];
                    s.read_exact(&mut l).map_err(io)?;
                    l[0] as usize
                }
                _ => return Err("proxy: bad SOCKS5 reply".into()),
            };
            let mut rest = vec![0u8; skip + 2];
            s.read_exact(&mut rest).map_err(io)?;
        }
        "http" => {
            let mut m = format!("CONNECT {host}:{port} HTTP/1.1\r\nHost: {host}:{port}\r\n");
            if let Some((u, pw)) = &p.user {
                use base64::Engine;
                m += &format!(
                    "Proxy-Authorization: Basic {}\r\n",
                    base64::engine::general_purpose::STANDARD.encode(format!("{u}:{pw}"))
                );
            }
            m += "\r\n";
            s.write_all(m.as_bytes()).map_err(io)?;
            let mut head = Vec::new();
            let mut b = [0u8; 1];
            while !head.ends_with(b"\r\n\r\n") && head.len() < 8192 {
                s.read_exact(&mut b).map_err(io)?;
                head.push(b[0]);
            }
            let line = String::from_utf8_lossy(&head);
            if !line.split_whitespace().nth(1).is_some_and(|c| c == "200") {
                return Err(format!(
                    "proxy: CONNECT refused: {}",
                    line.lines().next().unwrap_or("")
                ));
            }
        }
        other => return Err(format!("proxy: unsupported scheme {other}")),
    }
    Ok(s)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn udp_header_round_trip() {
        let a: SocketAddr = "203.0.113.7:3478".parse().unwrap();
        let w = udp_wrap(a, b"stun");
        assert_eq!(&w[..10], &[0, 0, 0, 1, 203, 0, 113, 7, 0x0d, 0x96]);
        assert_eq!(udp_unwrap(&w), Some((a, 10)));
        assert_eq!(&w[10..], b"stun");
        // v4-mapped IPv6 from the relay is the IPv4 sender; fragments are dropped.
        let mut v6 = vec![0, 0, 0, 4];
        v6.extend(
            std::net::Ipv4Addr::new(203, 0, 113, 7)
                .to_ipv6_mapped()
                .octets(),
        );
        v6.extend(3478u16.to_be_bytes());
        assert_eq!(udp_unwrap(&v6), Some((a, 22)));
        assert_eq!(udp_unwrap(&[0, 0, 1, 1, 1, 2, 3, 4, 0, 1]), None);
        assert_eq!(udp_unwrap(&[0, 0, 0, 1, 1]), None);
    }

    #[test]
    fn an_ipv6_relay_is_refused() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("socks5://{}", listener.local_addr().unwrap());
        let proxy = std::thread::spawn(move || {
            let (mut s, _) = listener.accept().unwrap();
            s.read_exact(&mut [0; 3]).unwrap();
            s.write_all(&[5, 0]).unwrap();
            s.read_exact(&mut [0; 10]).unwrap();
            let mut reply = vec![5, 0, 0, 4, 0x20, 0x01];
            reply.resize(22, 1);
            s.write_all(&reply).unwrap();
        });
        assert!(udp_relay(&url).is_err_and(|e| e.contains("IPv6")));
        proxy.join().unwrap();
    }

    #[test]
    fn proxy_urls() {
        let p = parse_proxy("socks5://us%40r:p%3Ass@10.0.0.1:1080").unwrap();
        assert_eq!(
            (p.scheme.as_str(), p.host.as_str(), p.port),
            ("socks5", "10.0.0.1", 1080)
        );
        assert_eq!(p.user, Some(("us@r".into(), "p:ss".into())));
        assert!(parse_proxy("http://h:3128").unwrap().user.is_none());
        assert!(parse_proxy("h:1").is_err());
    }
}
