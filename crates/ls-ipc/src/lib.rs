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
    /// provider errors (docs/music-api.md).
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

/// Runtime directory with the daemon sockets: `$LS_RUN_DIR`, default `/run/librestation`.
/// Replaces a small state file so that a crash or power loss leaves either the old or the
/// new contents, never a truncated file: write a sibling, fsync it, rename, fsync the directory.
pub fn write_atomic(path: impl AsRef<Path>, bytes: &[u8]) -> std::io::Result<()> {
    use std::io::Write;
    let path = path.as_ref();
    let mut tmp = path.as_os_str().to_owned();
    tmp.push(".tmp");
    let tmp = PathBuf::from(tmp);
    let mut f = std::fs::File::create(&tmp)?;
    f.write_all(bytes)?;
    f.sync_all()?;
    drop(f);
    std::fs::rename(&tmp, path)?;
    if let Some(dir) = path.parent().filter(|d| !d.as_os_str().is_empty()) {
        std::fs::File::open(dir)?.sync_all()?;
    }
    Ok(())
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

pub fn run_dir() -> PathBuf {
    std::env::var_os("LS_RUN_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("/run/librestation"))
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
    pub const MEDIAD: &str = "mediad";
    pub const AMBILIGHTD: &str = "ambilightd";
    pub const LLMD: &str = "llmd";
    pub const HASSD: &str = "hassd";
}

pub(crate) fn remove_stale_socket(path: &Path) {
    if let Ok(meta) = std::fs::symlink_metadata(path) {
        use std::os::unix::fs::FileTypeExt;
        if meta.file_type().is_socket() {
            let _ = std::fs::remove_file(path);
        }
    }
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
