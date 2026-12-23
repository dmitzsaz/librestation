//! Both subprocesses belong to the adapter. Restart them together: Shairport
//! maps NQPTP's shared memory and cannot follow a replacement clock itself.
use super::{Command, Config, Metadata, Msg, PlayState, Session, Status};
use futures_lite::{future::block_on, StreamExt};
use ls_media::artwork::{self, Artwork};
use std::collections::HashMap;
use std::fs::{self, OpenOptions};
use std::io::Read;
use std::net::IpAddr;
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
use std::path::Path;
use std::process::{Child, Command as Process, Stdio};
use std::sync::mpsc::{Receiver, RecvTimeoutError, Sender};
use std::sync::Mutex;
use std::thread;
use std::time::{Duration, Instant};
use zbus::blocking::{connection::Builder, fdo::DBusProxy, Connection};
use zbus::zvariant::{OwnedValue, Value};

const RUNTIME: &str = "/data/librestation/airplay";
const MUSIC: &str = "/data/librestation/room";
const COVERS: &str = "/run/librestation/airplay-covers";
const BUS: &str = "unix:path=/run/dbus/tidal_bus";
const SERVICE: &str = "org.gnome.ShairportSync.LibreStation";
const PATH: &str = "/org/gnome/ShairportSync";
const MAIN: &str = "org.gnome.ShairportSync";
const REMOTE: &str = "org.gnome.ShairportSync.RemoteControl";
const PROPERTIES: &str = "org.freedesktop.DBus.Properties";
const MPRIS: &str = "org.mpris.MediaPlayer2.ShairportSync.LibreStation";
const MPRIS_PATH: &str = "/org/mpris/MediaPlayer2";
const MPRIS_PLAYER: &str = "org.mpris.MediaPlayer2.Player";
type Properties = HashMap<String, OwnedValue>;
type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;

struct Helper(Child);

impl Helper {
    fn spawn(program: &str, args: &[&str], alsa: &Path) -> Result<Self> {
        let mut cmd = Process::new(Path::new(RUNTIME).join(program));
        cmd.args(args)
            .stdin(Stdio::null())
            .env("DBUS_SYSTEM_BUS_ADDRESS", BUS)
            .env("ALSA_CONFIG_PATH", alsa);
        #[cfg(target_os = "linux")]
        {
            use std::os::unix::process::CommandExt;
            let parent = std::process::id();
            // The supervisor may restart the adapter after a crash or SIGKILL.
            // Close the fork/prctl race as well. Only async-signal-safe calls.
            unsafe {
                cmd.pre_exec(move || {
                    if libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGTERM) == -1 {
                        return Err(std::io::Error::last_os_error());
                    }
                    if libc::getppid() as u32 != parent {
                        return Err(std::io::Error::from_raw_os_error(libc::ESRCH));
                    }
                    Ok(())
                });
            }
        }
        Ok(Self(cmd.spawn().map_err(|e| format!("{program}: {e}"))?))
    }

    fn check(&mut self, name: &str) -> Result<()> {
        if let Some(exit) = self.0.try_wait()? {
            return Err(format!("{name} exited: {exit}").into());
        }
        Ok(())
    }
}

impl Drop for Helper {
    fn drop(&mut self) {
        if matches!(self.0.try_wait(), Ok(None)) {
            // Give ALSA time to detach from the shared speaker mixer.
            unsafe {
                libc::kill(self.0.id() as i32, libc::SIGTERM);
            }
            for _ in 0..25 {
                if matches!(self.0.try_wait(), Ok(Some(_))) {
                    return;
                }
                thread::sleep(Duration::from_millis(20));
            }
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }
}

fn properties(bus: &Connection, iface: &str) -> zbus::Result<Properties> {
    bus.call_method(Some(SERVICE), PATH, Some(PROPERTIES), "GetAll", &(iface,))?
        .body()
        .deserialize()
}

fn position(bus: &Connection) -> zbus::Result<u64> {
    // MPRIS Position is computed from playout frames even for buffered audio.
    let response = bus.call_method(
        Some(MPRIS),
        MPRIS_PATH,
        Some(PROPERTIES),
        "Get",
        &(MPRIS_PLAYER, "Position"),
    )?;
    let us: OwnedValue = response.body().deserialize()?;
    Ok(i64::try_from(us)?.max(0) as u64 / 1000)
}

fn from_db(db: f64) -> Option<u8> {
    match db {
        -144.0 => Some(0),
        -30.0..=0.0 => Some(((db / 30. + 1.) * 100.).round() as u8),
        _ => None,
    }
}

fn to_db(level: u8) -> f64 {
    if level == 0 {
        -144.0
    } else {
        (level as f64 - 100.) * 0.3
    }
}

fn sync_volume(bus: &Connection, level: u8, session: bool) -> zbus::Result<()> {
    let db = to_db(level);
    if session {
        // The remote method sends a dvlc notification to the active phone.
        bus.call_method(
            Some(SERVICE),
            PATH,
            Some(REMOTE),
            "SetAirplayVolume",
            &(db,),
        )?;
    } else {
        // With no session the remote method is a no-op. Set the value used
        // by /info and GET_PARAMETER for the next sender instead.
        bus.call_method(
            Some(SERVICE),
            PATH,
            Some(PROPERTIES),
            "Set",
            &(MAIN, "Volume", Value::from(db)),
        )?;
    }
    Ok(())
}

fn send(bus: &Connection, command: Command) -> zbus::Result<()> {
    let set = |key: &str, value: Value<'_>| {
        bus.call_method(
            Some(MPRIS),
            MPRIS_PATH,
            Some(PROPERTIES),
            "Set",
            &(MPRIS_PLAYER, key, value),
        )
    };
    match command {
        Command::Remote(method) => bus.call_method(Some(SERVICE), PATH, Some(REMOTE), method, &()),
        Command::Disconnect => bus.call_method(Some(SERVICE), PATH, Some(MAIN), "DropSession", &()),
        Command::Shuffle(on) => set("Shuffle", on.into()),
        Command::LoopStatus(mode) => set("LoopStatus", mode.into()),
        Command::SyncVolume => return Ok(()), // wake-up only
    }?;
    Ok(())
}

fn string(props: &Properties, key: &str) -> Option<String> {
    let text = <&str>::try_from(props.get(key)?).ok()?.trim();
    (!text.is_empty()).then(|| text.chars().take(512).collect())
}

fn session(mut props: Properties) -> Option<Session> {
    // Shairport creates the player at SETUP, before a single frame has
    // reached the speaker. StreamType is published with the first frame.
    let stream = string(&props, "StreamType");
    let state = match string(&props, "PlayerState")?.as_str() {
        "Playing" if stream.is_none() => PlayState::Buffering,
        "Playing" => PlayState::Playing,
        "Paused" => PlayState::Paused,
        _ => return None, // Stopped may still carry metadata from the last sender.
    };
    let mut meta = props
        .remove("Metadata")
        .and_then(|v| Properties::try_from(v).ok())
        .unwrap_or_default();
    let artist = meta
        .remove("xesam:artist")
        .and_then(|v| Vec::<String>::try_from(v).ok())
        .map(|artists| artists.join(", ").chars().take(512).collect::<String>())
        .filter(|s| !s.is_empty());
    let duration_ms = meta
        .get("mpris:length")
        .and_then(|v| i64::try_from(v).ok())
        .filter(|v| *v > 0)
        .map(|v| v as u64 / 1000);
    let volume = props
        .get("AirplayVolume")
        .and_then(|v| f64::try_from(v).ok())
        .and_then(from_db);
    Some(Session {
        state,
        volume,
        sender: string(&props, "ClientName"),
        stream,
        metadata: Metadata {
            title: string(&meta, "xesam:title"),
            artist,
            album: string(&meta, "xesam:album"),
            art_url: string(&meta, "mpris:artUrl"),
            duration_ms,
        },
        position_ms: 0,
    })
}

fn publish(ip: IpAddr, uri: &str) -> Option<Artwork> {
    // Accept only Shairport's own flat cache, never a sender-selected path.
    let path = Path::new(uri.strip_prefix("file://")?);
    if path.parent()? != Path::new(COVERS) || !path.file_name()?.to_str()?.starts_with("cover-") {
        return None;
    }
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)
        .ok()?;
    if !file.metadata().ok()?.is_file() {
        return None;
    }
    let mut bytes = vec![];
    file.take(artwork::MAX_BYTES as u64 + 1)
        .read_to_end(&mut bytes)
        .ok()?;
    let mime = artwork::image_type(&bytes)?;
    Artwork::publish(ip, mime, bytes.into_boxed_slice()).ok()
}

fn run(
    cfg: &Config,
    epoch: u64,
    rx: &Receiver<Command>,
    tx: &Sender<Msg>,
    pending: &Mutex<Option<u8>>,
) -> Result<()> {
    if !super::valid_name(&cfg.name) {
        return Err("airplay.name must be a literal name of 1..50 bytes".into());
    }
    if cfg.artwork_ip.is_unspecified() || cfg.artwork_ip.is_multicast() {
        return Err("airplay.artwork_ip must name one local address".into());
    }
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(COVERS)?;
    let bus = Builder::address(BUS)?
        .method_timeout(Duration::from_millis(800))
        .build()?;
    let dbus = DBusProxy::new(&bus)?;
    if !dbus.name_has_owner("org.freedesktop.Avahi".try_into()?)? {
        return Err("waiting for Avahi".into());
    }
    // Keep the receiver's rate policy and its ALSA path paired. The stock
    // receiver config includes TIDAL's softvol and must stay independent.
    let music = Path::new(MUSIC);
    let shared_output =
        music.join("players.conf").is_file() && music.join("shairport-sync.conf").is_file();
    let (alsa, receiver) = if shared_output {
        (music.join("players.conf"), MUSIC)
    } else {
        (Path::new(RUNTIME).join("asound.conf"), RUNTIME)
    };
    let mut clock = Helper::spawn("nqptp", &[], &alsa)?;
    thread::sleep(Duration::from_millis(150));
    clock.check("nqptp")?;
    let mut sps = Helper::spawn(
        "shairport-sync",
        &[
            "-c",
            &format!("{receiver}/shairport-sync.conf"),
            "-a",
            &cfg.name,
        ],
        &alsa,
    )?;
    let deadline = Instant::now() + Duration::from_secs(5);
    for service in [SERVICE, MPRIS] {
        while dbus
            .get_connection_unix_process_id(service.try_into()?)
            .ok()
            != Some(sps.0.id())
        {
            if crate::STOP.load(std::sync::atomic::Ordering::Relaxed)
                || rx.try_recv() == Err(std::sync::mpsc::TryRecvError::Disconnected)
            {
                return Ok(());
            }
            sps.check("shairport-sync")?;
            if Instant::now() >= deadline {
                return Err(format!("D-Bus startup timeout for {service}").into());
            }
            thread::sleep(Duration::from_millis(100));
        }
    }
    let info = properties(&bus, MAIN)?;
    if string(&info, "Protocol").as_deref() != Some("AirPlay 2") {
        return Err("Shairport started without PTP, retrying in AirPlay 2 mode".into());
    }
    if info
        .get("NativeVolume")
        .and_then(|v| bool::try_from(v).ok())
        != Some(true)
    {
        return Err("install the Orion AirPlay runtime with native volume enabled".into());
    }
    // Only the owning RTSP sender emits this signal. Metadata also reflects
    // our own writes, so using it to drive Master would cause feedback loops.
    let proxy = zbus::blocking::Proxy::new(&bus, SERVICE, PATH, MAIN)?;
    let mut requests = block_on(proxy.inner().receive_signal("VolumeRequested"))?;
    let events = tx.clone();
    let _listener = bus.inner().executor().spawn(
        async move {
            while let Some(message) = requests.next().await {
                if let Some(level) = message.body().deserialize::<f64>().ok().and_then(from_db) {
                    if events.send(Msg::Volume(epoch, level)).is_err() {
                        break;
                    }
                }
            }
        },
        "airplay-volume",
    );
    log::info!("AirPlay 2 receiver ready: {}", cfg.name);
    let mut previous = Status::default();
    // Cache misses too. An unsupported cover must not trigger repeated
    // reads or publish attempts on every position update.
    let mut cover: Option<(String, Option<Artwork>)> = None;
    loop {
        clock.check("nqptp")?;
        sps.check("shairport-sync")?;
        let mut current = session(properties(&bus, REMOTE)?);
        let volume = pending.lock().unwrap().take();
        if let Some(level) = volume {
            sync_volume(&bus, level, current.is_some())?;
        }
        if let Some(s) = &mut current {
            let uri = s.metadata.art_url.take();
            if uri.as_ref() != cover.as_ref().map(|(key, _)| key) {
                cover = uri.map(|uri| {
                    let art = publish(cfg.artwork_ip, &uri);
                    (uri, art)
                });
            }
            s.metadata.art_url = cover
                .as_ref()
                .and_then(|(_, a)| a.as_ref())
                .map(|a| a.url.clone());
            if s.state != PlayState::Buffering {
                s.position_ms = position(&bus)
                    .unwrap_or_default()
                    .min(s.metadata.duration_ms.unwrap_or(u64::MAX));
            }
        } else {
            cover = None;
        }
        let status = Status {
            ready: true,
            shared_output,
            session: current,
            error: None,
        };
        if status != previous {
            tx.send(Msg::Status(epoch, status.clone()))?;
            previous = status;
        }
        match rx.recv_timeout(Duration::from_millis(400)) {
            Ok(command) => {
                if previous.session.is_some() {
                    if let Err(e) = send(&bus, command) {
                        log::warn!("AirPlay {command:?}: {e}");
                    }
                }
            }
            Err(RecvTimeoutError::Disconnected) => return Ok(()),
            Err(RecvTimeoutError::Timeout) => {}
        }
    }
}

pub(super) fn supervise(
    cfg: Config,
    epoch: u64,
    rx: Receiver<Command>,
    tx: Sender<Msg>,
    pending: &Mutex<Option<u8>>,
) {
    let mut delay = Duration::from_secs(1);
    loop {
        let start = Instant::now();
        let Err(e) = run(&cfg, epoch, &rx, &tx, pending) else {
            break;
        };
        log::warn!("AirPlay: {e}");
        let status = Status {
            error: Some(e.to_string()),
            ..Default::default()
        };
        if tx.send(Msg::Status(epoch, status)).is_err() {
            break;
        }
        if start.elapsed() > Duration::from_secs(60) {
            delay = Duration::from_secs(1);
        }
        // Never replay commands for a disconnected sender after recovery.
        while rx.try_recv().is_ok() {}
        if matches!(rx.recv_timeout(delay), Err(RecvTimeoutError::Disconnected)) {
            break;
        }
        delay = (delay * 2).min(Duration::from_secs(30));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use zbus::zvariant::Str;

    fn text(s: &str) -> OwnedValue {
        Str::from(s).into()
    }

    #[test]
    fn station_volume_round_trips_and_rejects_bad_sender_values() {
        assert_eq!(to_db(0), -144.0);
        assert_eq!(to_db(50), -15.0);
        assert_eq!(to_db(100), 0.0);
        assert_eq!(from_db(-30.0), Some(0));
        for level in 0..=100 {
            assert_eq!(from_db(to_db(level)), Some(level));
        }
        for db in [f64::NAN, f64::INFINITY, -31.0, 0.1] {
            assert_eq!(from_db(db), None);
        }
    }

    #[test]
    fn buffered_session_decodes_dbus_metadata_and_volume() {
        let artists = Value::from(vec!["One", "Two"]).try_into_owned().unwrap();
        let meta = Properties::from([
            ("xesam:title".into(), text("Музыка")),
            ("xesam:album".into(), text("Album")),
            ("xesam:artist".into(), artists),
            ("mpris:length".into(), 124_560_000i64.into()),
        ]);
        let props = Properties::from([
            ("PlayerState".into(), text("Playing")),
            ("StreamType".into(), text("Buffered")),
            ("ClientName".into(), text("Phone")),
            ("AirplayVolume".into(), (-15.0).into()),
            ("Metadata".into(), meta.into()),
        ]);
        let s = session(props).unwrap();
        assert_eq!(s.volume, Some(50));
        assert_eq!(s.state, PlayState::Playing);
        assert_eq!(s.sender.as_deref(), Some("Phone"));
        assert_eq!(s.stream.as_deref(), Some("Buffered"));
        assert_eq!(s.metadata.title.as_deref(), Some("Музыка"));
        assert_eq!(s.metadata.artist.as_deref(), Some("One, Two"));
        assert_eq!(s.metadata.album.as_deref(), Some("Album"));
        assert_eq!(s.metadata.duration_ms, Some(124_560));
    }

    #[test]
    fn paused_session_survives_without_tags_but_stopped_session_is_gone() {
        let props = |state| {
            Properties::from([
                ("PlayerState".into(), text(state)),
                ("AirplayVolume".into(), (-144.0).into()),
            ])
        };
        assert_eq!(
            session(props("Playing")).unwrap().state,
            PlayState::Buffering
        );
        let s = session(props("Paused")).unwrap();
        assert_eq!(s.state, PlayState::Paused);
        assert_eq!(s.metadata, Metadata::default());
        assert_eq!(s.volume, Some(0));
        for state in ["Not Available", "Stopped", ""] {
            assert!(session(props(state)).is_none());
        }
        let accepts = |state| {
            Status {
                ready: true,
                session: session(props(state)),
                ..Status::default()
            }
            .accepts_volume()
        };
        assert!(!accepts("Stopped"));
        assert!(!accepts("Playing")); // SETUP before the first frame
        assert!(accepts("Paused"));
    }

    #[test]
    fn artwork_is_restricted_to_the_receiver_cache() {
        let ip = std::net::Ipv4Addr::LOCALHOST.into();
        for uri in [
            "http://example.org/a.jpg",
            "file:///etc/cover-a.jpg",
            "file:///run/librestation/airplay-covers/../cover-a.jpg",
        ] {
            assert!(publish(ip, uri).is_none());
        }
    }
}
