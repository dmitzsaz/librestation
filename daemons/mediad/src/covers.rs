//! The covers of the players, for Home Assistant and the app. An adapter without a public
//! link puts the picture into [`ls_ipc::covers_dir`] and names it in `metadata.art_url` as
//! `file://…`. Only mediad serves it, and no other file. Image bytes never travel over the
//! event bus.
use ls_media::artwork;
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::io::{self, Read, Write};
use std::net::{IpAddr, Ipv4Addr, TcpListener, TcpStream, UdpSocket};
use std::os::unix::fs::OpenOptionsExt;
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

struct Cover {
    uri: String,
    /// `None` keeps a picture that cannot be read from being tried again and again.
    picture: Option<Picture>,
}

#[derive(Clone)]
struct Picture {
    path: String,
    mime: &'static str,
    bytes: Arc<[u8]>,
}

pub struct Covers {
    port: u16,
    /// By player. A replaced cover is gone at once.
    current: Arc<Mutex<BTreeMap<String, Cover>>>,
}

impl Covers {
    pub fn start() -> io::Result<Self> {
        let listener = TcpListener::bind((Ipv4Addr::UNSPECIFIED, 0))?;
        let port = listener.local_addr()?.port();
        let current = Arc::<Mutex<BTreeMap<String, Cover>>>::default();
        let covers = Arc::clone(&current);
        // A single worker, bounded headers and short timeouts. The daemon never waits for a
        // slow client.
        thread::Builder::new()
            .name("covers".into())
            .spawn(move || {
                for socket in listener.incoming() {
                    match socket {
                        Ok(socket) => {
                            let _ = serve(socket, &covers);
                        }
                        Err(e) => {
                            log::warn!("covers: {e}");
                            thread::sleep(Duration::from_secs(1));
                        }
                    }
                }
            })?;
        Ok(Self { port, current })
    }

    /// Puts the link to a local cover into a `player.update`, also for its item and context.
    pub fn publish(&mut self, update: &mut Value) {
        let Some(player) = update["player"]
            .as_str()
            .filter(|p| Path::new(p).file_name().is_some_and(|name| name == *p))
            .map(str::to_string)
        else {
            return;
        };
        if update.get("metadata").is_none() {
            return; // Only the state or the position.
        }
        let mut current = self.current.lock().unwrap();
        let uri = update["metadata"]["art_url"].as_str();
        let Some(uri) = uri.filter(|u| u.starts_with("file:")) else {
            current.remove(&player);
            return;
        };
        if current.get(&player).is_none_or(|c| c.uri != uri) {
            // Shairport deletes every other file of its directory, so each player has its own.
            let picture = read(uri, &ls_ipc::covers_dir(&player));
            if let Err(e) = &picture {
                log::warn!("cover of {player}: {e}");
            }
            let cover = Cover {
                uri: uri.into(),
                picture: picture.ok(),
            };
            current.insert(player.clone(), cover);
        }
        let url = current[&player]
            .picture
            .as_ref()
            .zip(lan_address())
            .map(|(p, ip)| format!("http://{ip}:{}{}", self.port, p.path));
        update["metadata"]["art_url"] = json!(url);
        for part in ["item", "context"] {
            if let (Some(url), Some(Value::Object(part))) = (&url, update.get_mut(part)) {
                part.insert("image".into(), json!(url));
            }
        }
    }

    pub fn remove(&mut self, player: &str) {
        self.current.lock().unwrap().remove(player);
    }

    pub fn retain(&mut self, known: impl Fn(&str) -> bool) {
        self.current.lock().unwrap().retain(|p, _| known(p));
    }
}

/// The address other devices in the network reach the station at. Connecting a UDP socket
/// sends nothing, it only selects the route.
fn lan_address() -> Option<IpAddr> {
    let socket = UdpSocket::bind((Ipv4Addr::UNSPECIFIED, 0)).ok()?;
    socket.connect((Ipv4Addr::new(192, 0, 2, 1), 9)).ok()?;
    Some(socket.local_addr().ok()?.ip())
}

fn read(uri: &str, dir: &Path) -> io::Result<Picture> {
    // Only the player's flat directory, whatever path it names.
    let path = Path::new(uri.strip_prefix("file://").unwrap_or_default());
    if path.parent() != Some(dir) || path.file_name().is_none() {
        return Err(io::Error::other("not in the cover directory"));
    }
    let file = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)?;
    if !file.metadata()?.is_file() {
        return Err(io::Error::other("not a file"));
    }
    let mut bytes = vec![];
    file.take(artwork::MAX_BYTES as u64 + 1)
        .read_to_end(&mut bytes)?;
    let mime = artwork::image_type(&bytes).ok_or_else(|| io::Error::other("unknown image"))?;
    let mut secret = [0; 16];
    std::fs::File::open("/dev/urandom")?.read_exact(&mut secret)?;
    Ok(Picture {
        path: format!("/cover/{:032x}", u128::from_be_bytes(secret)),
        mime,
        bytes: bytes.into(),
    })
}

fn serve(mut socket: TcpStream, covers: &Mutex<BTreeMap<String, Cover>>) -> io::Result<()> {
    socket.set_write_timeout(Some(Duration::from_secs(2)))?;
    let deadline = Instant::now() + Duration::from_secs(2);
    let mut buf = [0; 8192];
    let mut used = 0;
    loop {
        if used == buf.len() {
            return Ok(());
        }
        let Some(left) = deadline
            .checked_duration_since(Instant::now())
            .filter(|left| !left.is_zero())
        else {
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
    let picture = match first.split(|b| *b == b' ').collect::<Vec<_>>()[..] {
        [b"GET" | b"HEAD", path, b"HTTP/1.1" | b"HTTP/1.0"] => covers
            .lock()
            .unwrap()
            .values()
            .filter_map(|c| c.picture.as_ref())
            .find(|p| p.path.as_bytes() == path)
            .cloned(),
        _ => None,
    };
    let Some(Picture { mime, bytes, .. }) = picture else {
        return socket.write_all(
            b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
        );
    };
    write!(
        socket,
        "HTTP/1.1 200 OK\r\nContent-Type: {mime}\r\nContent-Length: {}\r\n\
         Cache-Control: private, max-age=300\r\nX-Content-Type-Options: nosniff\r\n\
         Connection: close\r\n\r\n",
        bytes.len()
    )?;
    if first.starts_with(b"GET") {
        let mut remaining = &bytes[..];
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

    const PNG: &[u8] = b"\x89PNG\r\n\x1a\n123";

    fn picture(dir: &Path, name: &str) -> io::Result<Picture> {
        read(&format!("file://{}/{name}", dir.display()), dir)
    }

    #[test]
    fn only_pictures_of_the_cover_directory_are_read() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("covers");
        std::fs::create_dir_all(dir.join("sub")).unwrap();
        std::fs::write(dir.join("a"), PNG).unwrap();
        std::fs::write(dir.join("text"), "secret").unwrap();
        std::fs::write(dir.join("sub/b"), PNG).unwrap();
        std::fs::write(tmp.path().join("c"), PNG).unwrap();
        std::os::unix::fs::symlink(tmp.path().join("c"), dir.join("link")).unwrap();
        assert_eq!(*picture(&dir, "a").unwrap().bytes, *PNG);
        for name in ["text", "sub", "sub/b", "../c", "link", "..", "missing"] {
            assert!(picture(&dir, name).is_err(), "{name}");
        }
        assert!(read("http://example.org/a", &dir).is_err());
    }

    #[test]
    fn only_the_current_cover_is_served() {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::write(tmp.path().join("a"), PNG).unwrap();
        let mut covers = Covers::start().unwrap();
        let shown = picture(tmp.path(), "a").unwrap();
        let path = shown.path.clone();
        covers.current.lock().unwrap().insert(
            "test".into(),
            Cover {
                uri: "file:///a".into(),
                picture: Some(shown),
            },
        );
        let port = covers.port;
        let request = |method: &str, path: &str| {
            let mut socket = TcpStream::connect((Ipv4Addr::LOCALHOST, port)).unwrap();
            write!(
                socket,
                "{method} {path} HTTP/1.1\r\nHost: localhost\r\n\r\n"
            )
            .unwrap();
            let mut response = Vec::new();
            socket.read_to_end(&mut response).unwrap();
            response
        };
        let head = request("HEAD", &path);
        assert!(head
            .starts_with(b"HTTP/1.1 200 OK\r\nContent-Type: image/png\r\nContent-Length: 11\r\n"));
        assert!(head.ends_with(b"\r\n\r\n"));
        assert_eq!(request("GET", &path), [&head[..], PNG].concat());
        assert!(request("GET", "/cover/other").starts_with(b"HTTP/1.1 404"));
        assert!(request("POST", &path).starts_with(b"HTTP/1.1 404"));
        // A position leaves the cover alone, a track without one removes it.
        covers.publish(&mut json!({"player":"test","position_ms":1}));
        assert!(request("GET", &path).starts_with(b"HTTP/1.1 200"));
        let mut link = json!({"player":"test","metadata":{"art_url":"https://example.org/a"}});
        covers.publish(&mut link);
        assert_eq!(link["metadata"]["art_url"], "https://example.org/a");
        assert!(request("GET", &path).starts_with(b"HTTP/1.1 404"));
    }
}
