//! One short-lived URL for the current track's cover. Never put
//! image bytes on the event bus, and never serve a caller-supplied path.
use std::io::{self, Read, Write};
use std::net::{IpAddr, TcpListener, TcpStream};
use std::sync::mpsc::{self, RecvTimeoutError, Sender};
use std::thread;
use std::time::{Duration, Instant};
use symphonia::core::meta::{Metadata, StandardVisualKey, Visual};

pub(super) const MAX_BYTES: usize = 8 * 1024 * 1024;

/// Dropping this with the playback session retires its URL and releases the image.
pub struct Artwork {
    pub url: String,
    _lease: Sender<()>,
}

pub(super) fn image_type(bytes: &[u8]) -> Option<&'static str> {
    if bytes.len() > MAX_BYTES {
        return None;
    }
    if bytes.starts_with(b"\xff\xd8\xff") {
        Some("image/jpeg")
    } else if bytes.starts_with(b"\x89PNG\r\n\x1a\n") {
        Some("image/png")
    } else if bytes.starts_with(b"RIFF") && bytes.get(8..12) == Some(b"WEBP") {
        Some("image/webp")
    } else {
        None
    }
}

pub(super) fn embedded(mut metadata: Metadata<'_>) -> Option<(&'static str, Box<[u8]>)> {
    let mut fallback = None;
    loop {
        let rev = metadata.current()?;
        let pictures = rev
            .media
            .visuals
            .iter()
            .chain(rev.per_track.iter().flat_map(|t| &t.metadata.visuals));
        for Visual { data, usage, .. } in pictures {
            if let Some(mime) = image_type(data) {
                if *usage == Some(StandardVisualKey::FrontCover) {
                    return Some((mime, data.clone()));
                }
                fallback.get_or_insert_with(|| (mime, data.clone()));
            }
        }
        if metadata.pop().is_none() {
            return fallback;
        }
    }
}

impl Artwork {
    pub(super) fn publish(ip: IpAddr, mime: &'static str, bytes: Box<[u8]>) -> io::Result<Self> {
        let mut secret = [0; 16];
        std::fs::File::open("/dev/urandom")?.read_exact(&mut secret)?;
        let path = format!("/cover/{:032x}", u128::from_be_bytes(secret));
        let listener = TcpListener::bind((ip, 0))?;
        listener.set_nonblocking(true)?;
        let url = format!("http://{}{path}", listener.local_addr()?);
        let (lease, closed) = mpsc::channel();
        thread::Builder::new()
            .name("media-cover".into())
            .spawn(move || {
                // A single worker, bounded headers and short timeouts. Neither
                // the decoder nor the daemon waits for a slow client.
                while let Err(RecvTimeoutError::Timeout) =
                    closed.recv_timeout(Duration::from_millis(40))
                {
                    match listener.accept() {
                        Ok((socket, _)) => {
                            let _ = serve(socket, &path, mime, &bytes);
                        }
                        Err(e) if e.kind() == io::ErrorKind::WouldBlock => {}
                        Err(_) => break,
                    }
                }
            })?;
        Ok(Self { url, _lease: lease })
    }
}

fn serve(mut socket: TcpStream, path: &str, mime: &str, bytes: &[u8]) -> io::Result<()> {
    socket.set_nonblocking(false)?;
    socket.set_write_timeout(Some(Duration::from_secs(2)))?;
    let deadline = Instant::now() + Duration::from_secs(2);
    let mut buf = [0; 8192];
    let mut used = 0;
    loop {
        if used == buf.len() {
            return Ok(());
        }
        let Some(left) = deadline.checked_duration_since(Instant::now()) else {
            return Ok(());
        };
        socket.set_read_timeout(Some(left))?;
        let n = socket.read(&mut buf[used..])?;
        if n == 0 {
            return Ok(());
        }
        let scan = used.saturating_sub(3);
        used += n;
        if buf[scan..used].windows(4).any(|w| w == b"\r\n\r\n") {
            break;
        }
    }
    let first = buf[..used]
        .split(|b| *b == b'\r')
        .next()
        .unwrap_or_default();
    let mut parts = first.split(|b| *b == b' ');
    let method = parts.next();
    if !matches!(method, Some(b"GET" | b"HEAD"))
        || parts.next() != Some(path.as_bytes())
        || !matches!(parts.next(), Some(b"HTTP/1.1" | b"HTTP/1.0"))
        || parts.next().is_some()
    {
        return socket.write_all(
            b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
        );
    }
    write!(
        socket,
        "HTTP/1.1 200 OK\r\nContent-Type: {mime}\r\nContent-Length: {}\r\n\
         Cache-Control: private, max-age=300\r\nX-Content-Type-Options: nosniff\r\n\
         Connection: close\r\n\r\n",
        bytes.len()
    )?;
    if method == Some(b"GET") {
        let mut remaining = bytes;
        let deadline = Instant::now() + Duration::from_secs(3);
        while !remaining.is_empty() && Instant::now() < deadline {
            let n = socket.write(remaining)?;
            if n == 0 {
                break;
            }
            remaining = &remaining[n..];
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::Ipv4Addr;

    #[test]
    fn only_supported_images_within_the_limit() {
        assert_eq!(image_type(b"\xff\xd8\xff"), Some("image/jpeg"));
        assert_eq!(image_type(b"\x89PNG\r\n\x1a\n"), Some("image/png"));
        assert_eq!(image_type(b"RIFF....WEBP"), Some("image/webp"));
        assert_eq!(image_type(b"RIFF....WAVE"), None);
        assert_eq!(image_type(b"<svg/>"), None);
        let mut large = vec![0; MAX_BYTES + 1];
        large[..3].copy_from_slice(b"\xff\xd8\xff");
        assert_eq!(image_type(&large), None);
    }

    #[test]
    fn temporary_endpoint_only_serves_the_exact_cover() {
        let art =
            Artwork::publish(Ipv4Addr::LOCALHOST.into(), "image/png", Box::new([1, 2, 3])).unwrap();
        let uri = art.url.parse::<ureq::http::Uri>().unwrap();
        let request = |method: &str, path: &str| {
            let mut socket = TcpStream::connect(uri.authority().unwrap().as_str()).unwrap();
            socket
                .set_read_timeout(Some(Duration::from_secs(2)))
                .unwrap();
            write!(
                socket,
                "{method} {path} HTTP/1.1\r\nHost: localhost\r\n\r\n"
            )
            .unwrap();
            let mut response = Vec::new();
            socket.read_to_end(&mut response).unwrap();
            response
        };
        let head = request("HEAD", uri.path());
        assert!(head
            .starts_with(b"HTTP/1.1 200 OK\r\nContent-Type: image/png\r\nContent-Length: 3\r\n"));
        assert!(head.ends_with(b"\r\n\r\n"));
        assert_eq!(request("GET", uri.path()), [&head[..], &[1, 2, 3]].concat());
        assert!(request("GET", "/cover/other").starts_with(b"HTTP/1.1 404"));
        assert!(request("POST", uri.path()).starts_with(b"HTTP/1.1 404"));
    }
}
