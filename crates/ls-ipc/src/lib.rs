//! Local IPC for librestation daemons.
//!
//! Wire format: one JSON object per line over a Unix stream socket.
//!
//! * client → server: `{"id": 7, "method": "volume.set", "params": {...}}`
//!   (`id` may be omitted for fire-and-forget notifications);
//! * server → client: `{"id": 7, "result": ...}` or `{"id": 7, "error": {"code": .., "message": ..}}`;
//! * server → client events: `{"event": "volume.changed", "data": {...}}`.
//!
//! Subscriptions are handled by the library: `{"method": "subscribe", "params": {"topics": ["volume.", "input."]}}`
//! makes the client receive every event whose name starts with one of the prefixes (`"*"` = all).
//!
//! The format is deliberately trivial so that BusyBox `nc -U` / `socat` are enough for debugging
//! on the device.

mod client;
mod outbox;
pub mod room;
mod server;
pub mod voice;

pub use client::{codes, Client, Link, LinkEvent};
pub use server::{ClientId, Server, ServerMsg};

use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::path::{Path, PathBuf};

/// Request sent by a client.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Request {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub id: Option<u64>,
    pub method: String,
    #[serde(default, skip_serializing_if = "Value::is_null")]
    pub params: Value,
}

/// Error object of a failed request.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct RpcError {
    pub code: i32,
    pub message: String,
    /// Machine-readable details, e.g. `{"reason": "not_found", "retryable": false}` for
    /// provider errors.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub data: Option<Value>,
}

impl RpcError {
    pub const PARSE: i32 = -32700;
    pub const NO_METHOD: i32 = -32601;
    pub const BAD_PARAMS: i32 = -32602;
    pub const INTERNAL: i32 = -32603;
    /// The operation is valid but refused in the current state (e.g. display lease lost).
    pub const REFUSED: i32 = 1;
    /// Hardware output is disabled by configuration.
    pub const DISABLED: i32 = 2;
    /// A content provider (e.g. TIDAL) answered with an error; `data.reason` says which.
    pub const PROVIDER: i32 = 3;

    pub fn new(code: i32, message: impl Into<String>) -> Self {
        RpcError {
            code,
            message: message.into(),
            data: None,
        }
    }
    pub fn with_data(mut self, data: Value) -> Self {
        self.data = Some(data);
        self
    }
    pub fn no_method(m: &str) -> Self {
        Self::new(Self::NO_METHOD, format!("unknown method: {m}"))
    }
    pub fn bad_params(msg: impl Into<String>) -> Self {
        Self::new(Self::BAD_PARAMS, msg)
    }
    pub fn refused(msg: impl Into<String>) -> Self {
        Self::new(Self::REFUSED, msg)
    }
}

impl std::fmt::Display for RpcError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "rpc error {}: {}", self.code, self.message)
    }
}
impl std::error::Error for RpcError {}

/// Server → client message.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(untagged)]
pub enum Outgoing {
    Response {
        id: u64,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        result: Option<Value>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        error: Option<RpcError>,
    },
    Event(Event),
}

/// Broadcast event.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Event {
    pub event: String,
    #[serde(default)]
    pub data: Value,
}

pub type RpcResult = Result<Value, RpcError>;

/// Decodes `params` into a typed struct, mapping failures to `BAD_PARAMS`.
pub fn params<T: serde::de::DeserializeOwned>(v: &Value) -> Result<T, RpcError> {
    let v = if v.is_null() {
        Value::Object(Default::default())
    } else {
        v.clone()
    };
    serde_json::from_value(v).map_err(|e| RpcError::bad_params(e.to_string()))
}

/// Replaces a small state file so that a crash or power loss leaves either the old or the
/// new contents, never a truncated file: write a sibling, fsync it, rename, fsync the directory.
pub fn write_atomic(path: impl AsRef<Path>, bytes: &[u8]) -> std::io::Result<()> {
    let path = path.as_ref();
    write_locked(&lock_dir(path)?, path, bytes)
}

/// Keeps other processes and threads from replacing files next to `path` until it is dropped.
/// Hold it from reading a file that several of them change until it is written.
pub fn lock_dir(path: &Path) -> std::io::Result<std::fs::File> {
    let dir = path.parent().filter(|d| !d.as_os_str().is_empty());
    let dir = std::fs::File::open(dir.unwrap_or(Path::new(".")))?;
    dir.lock()?;
    Ok(dir)
}

/// [`write_atomic`] for a caller that has the lock of the directory.
pub fn write_locked(dir: &std::fs::File, path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    use std::io::Write;
    let mut tmp = path.as_os_str().to_owned();
    tmp.push(".tmp");
    let tmp = PathBuf::from(tmp);
    use std::os::unix::fs::OpenOptionsExt;
    let mut f = std::fs::OpenOptions::new()
        .create(true)
        .truncate(true)
        .write(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW)
        .open(&tmp)?;
    f.write_all(bytes)?;
    f.sync_all()?;
    drop(f);
    std::fs::rename(&tmp, path)?;
    dir.sync_all()
}

/// Debounced, retried persistence of one state file: `mark` after every change, `poll` from
/// the main loop. A failed save stays pending and is retried every 5 s (logged once), so a
/// transient storage error never loses the latest state.
#[derive(Debug, Default)]
pub struct Saver {
    due: Option<std::time::Instant>,
    failing: bool,
}

impl Saver {
    const RETRY: std::time::Duration = std::time::Duration::from_secs(5);

    /// The state changed: save it `delay` after the last change.
    pub fn mark(&mut self, now: std::time::Instant, delay: std::time::Duration) {
        self.due = Some(now + delay);
    }

    pub fn pending(&self) -> bool {
        self.due.is_some()
    }

    pub fn poll(
        &mut self,
        now: std::time::Instant,
        what: &str,
        save: impl FnOnce() -> std::io::Result<()>,
    ) {
        if !self.due.is_some_and(|t| now >= t) {
            return;
        }
        match save() {
            Ok(()) => {
                if self.failing {
                    log::info!("{what}: saved again");
                }
                self.due = None;
                self.failing = false;
            }
            Err(e) => {
                if !self.failing {
                    log::error!("{what}: {e} (retrying every {} s)", Self::RETRY.as_secs());
                }
                self.failing = true;
                self.due = Some(now + Self::RETRY);
            }
        }
    }
}

/// Place names accepted by both station settings and local forecasts.
pub fn valid_place_name(name: &str) -> bool {
    (2..=64).contains(&name.chars().count())
        && name.split(' ').all(|word| {
            word.starts_with(char::is_alphabetic)
                && word
                    .chars()
                    .all(|c| c.is_alphabetic() || matches!(c, '-' | '\'' | '’'))
        })
}

/// Update only fields approved by the owning service. Keep unknown fields and secrets.
pub fn save_settings(path: Option<&std::path::Path>, fields: &[(&str, Value)]) -> RpcResult {
    let Some(path) = path else {
        return Err(RpcError::refused("no configuration file"));
    };
    let failed = |e: std::io::Error| RpcError::new(RpcError::INTERNAL, e.to_string());
    let dir = lock_dir(path).map_err(failed)?;
    let mut config: Value = serde_json::from_slice(&std::fs::read(path).map_err(failed)?)
        .map_err(|_| RpcError::refused("invalid configuration"))?;
    for (key, value) in fields {
        let mut at = &mut config;
        for part in key.split('.') {
            if at.is_null() {
                *at = serde_json::json!({});
            }
            at = at
                .as_object_mut()
                .ok_or_else(|| RpcError::refused("invalid configuration"))?
                .entry(part)
                .or_insert(Value::Null);
        }
        *at = value.clone();
    }
    write_locked(&dir, path, format!("{config:#}\n").as_bytes()).map_err(failed)?;
    Ok(Value::Null)
}

pub fn run_dir() -> PathBuf {
    std::env::var_os("LS_RUN_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("/run/librestation"))
}

/// Local pictures a player names in `metadata.art_url`. mediad serves them.
pub fn covers_dir(player: &str) -> PathBuf {
    run_dir().join("covers").join(player)
}

/// Well-known socket of a service (`maind`, `mediad`, ...).
pub fn socket_path(service: &str) -> PathBuf {
    run_dir().join(format!("{service}.sock"))
}

/// Socket names used across the stack.
pub mod services {
    pub const MAIND: &str = "maind";
    /// Raw voice PCM stream published by maind (see `maind::voice`).
    pub const VOICE: &str = "voice";
    pub const TIDAL: &str = "tidal";
    pub const AIRPLAY: &str = "airplay";
    pub const MEDIAD: &str = "mediad";
    pub const AMBILIGHTD: &str = "ambilightd";
    pub const LLMD: &str = "llmd";
    pub const HASSD: &str = "hassd";
}

/// One lock per listening socket. Never unlink the lock file: it names the same inode
/// across restarts, including the interval between removing and binding a stale socket.
pub fn instance_lock(path: &Path) -> std::io::Result<std::fs::File> {
    use std::os::fd::AsRawFd;
    use std::os::unix::fs::OpenOptionsExt;
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let mut name = path.as_os_str().to_owned();
    name.push(".lock");
    let file = std::fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW)
        .open(name)?;
    // SAFETY: the live descriptor is held until the owner drops the returned File.
    if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } != 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(file)
}

pub fn listen(path: &Path) -> std::io::Result<(std::os::unix::net::UnixListener, std::fs::File)> {
    let lock = instance_lock(path)?;

    if let Ok(meta) = std::fs::symlink_metadata(path) {
        use std::os::unix::fs::FileTypeExt;
        if meta.file_type().is_socket() {
            // Older versions do not take the lock.
            match std::os::unix::net::UnixStream::connect(path) {
                Ok(_) => return Err(std::io::ErrorKind::AddrInUse.into()),
                Err(e) if e.kind() == std::io::ErrorKind::ConnectionRefused => {
                    std::fs::remove_file(path)?
                }
                Err(e) => return Err(e),
            }
        }
    }
    Ok((std::os::unix::net::UnixListener::bind(path)?, lock))
}

#[cfg(test)]
mod tests;

/// Minimal stderr logger: `LS_LOG=debug|info|warn|error` (default `info`). Output goes to
/// stderr so the supervisor (init script / runit) decides where logs end up.
pub fn init_logging(name: &'static str) {
    struct L {
        name: &'static str,
    }
    impl log::Log for L {
        fn enabled(&self, m: &log::Metadata) -> bool {
            m.level() <= log::max_level()
        }
        fn log(&self, r: &log::Record) {
            if self.enabled(r.metadata()) {
                let t = std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .unwrap_or_default();
                eprintln!(
                    "{}.{:03} {} {:5} {}",
                    t.as_secs(),
                    t.subsec_millis(),
                    self.name,
                    r.level(),
                    r.args()
                );
            }
        }
        fn flush(&self) {}
    }
    let level = match std::env::var("LS_LOG").as_deref() {
        Ok("debug") => log::LevelFilter::Debug,
        Ok("trace") => log::LevelFilter::Trace,
        Ok("warn") => log::LevelFilter::Warn,
        Ok("error") => log::LevelFilter::Error,
        _ => log::LevelFilter::Info,
    };
    let _ = log::set_boxed_logger(Box::new(L { name })).map(|()| log::set_max_level(level));
}
