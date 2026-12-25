//! Station-owned MCP settings and blocking Streamable HTTP client.
//! No OpenAI credentials, proxy, shell commands or server URLs supplied by a model.
mod client;
pub mod oauth;

pub use client::{follow, Completion, DataError, Outcome, Session, Tool};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io::{self, Write};
use std::os::fd::AsRawFd;
use std::os::unix::fs::OpenOptionsExt;
use std::path::PathBuf;
use std::time::Duration;
use url::Url;

pub type Result<T> = std::result::Result<T, String>;

#[derive(Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Auth {
    #[default]
    None,
    Bearer(String),
    /// No grant yet, or logged out. Never silently fall back to anonymous access.
    OAuth(Option<oauth::Grant>),
}

#[derive(Clone, PartialEq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Wake {
    #[default]
    Off,
    Own,
    All,
    Project(String),
    Thread(String),
}

#[derive(Clone, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Server {
    pub url: String,
    pub enabled: bool,
    pub description: String,
    pub allowed_tools: Option<BTreeSet<String>>,
    /// Local safety declaration, independent of discovery and access control.
    #[serde(skip_serializing_if = "BTreeSet::is_empty")]
    pub read_only_tools: BTreeSet<String>,
    pub timeout_ms: u64,
    pub auth: Auth,
    pub wake: Wake,
}

impl Default for Server {
    fn default() -> Self {
        Self {
            url: String::new(),
            enabled: true,
            description: String::new(),
            allowed_tools: None,
            read_only_tools: BTreeSet::new(),
            timeout_ms: 15000,
            auth: Auth::None,
            wake: Wake::Off,
        }
    }
}

impl Server {
    /// Omit paths and query parameters, which can contain secrets.
    pub fn origin(&self) -> Result<String> {
        Ok(http_url(&self.url)?.origin().ascii_serialization())
    }

    pub fn validate(&self, name: &str) -> Result<()> {
        if !(1..=24).contains(&name.len())
            || !name
                .bytes()
                .all(|c| c.is_ascii_alphanumeric() || c == b'-' || c == b'_')
            || name.contains("__")
            || name.ends_with('_')
        {
            return Err("use a 1–24 character server name (letters, digits, hyphens, single inner underscores)".into());
        }
        let url = http_url(&self.url)?;
        if self.description.len() > 512 || self.description.chars().any(char::is_control) {
            return Err("description must fit on one line (512 bytes)".into());
        }
        if !(100..=120000).contains(&self.timeout_ms) {
            return Err("timeout must be 100–120000 ms".into());
        }
        if self.read_only_tools.iter().any(|name| {
            name.is_empty() || name.len() > 256 || name == "*" || name.chars().any(char::is_control)
        }) {
            return Err("read-only tools require exact tool names".into());
        }
        match &self.auth {
            Auth::OAuth(grant) => {
                oauth::validate_url(&url)?;
                if let Some(grant) = grant {
                    grant.validate(&url)?;
                }
            }
            Auth::Bearer(t) if !valid_token(t) => return Err("invalid bearer token".into()),
            _ => {}
        }
        Ok(())
    }

    pub fn timeout(&self) -> Duration {
        Duration::from_millis(self.timeout_ms)
    }

    /// Rotated OAuth tokens are not a settings change. Grant::access rereads them.
    pub fn same_settings(&self, new: &Self) -> bool {
        let mut new = new.clone();
        if let (Auth::OAuth(Some(a)), Auth::OAuth(Some(b))) = (&self.auth, &new.auth) {
            if a.login == b.login {
                new.auth = self.auth.clone();
            }
        }
        *self == new
    }

    pub fn available(&self) -> bool {
        self.enabled && !matches!(self.auth, Auth::OAuth(None))
    }

    pub fn allows(&self, tool: &str) -> bool {
        self.allowed_tools
            .as_ref()
            .is_none_or(|set| set.contains(tool))
    }
}

fn http_url(s: &str) -> Result<Url> {
    Url::parse(s)
        .ok()
        .filter(|u| {
            matches!(u.scheme(), "http" | "https")
                && u.host().is_some()
                && u.username().is_empty()
                && u.password().is_none()
                && u.fragment().is_none()
        })
        .ok_or_else(|| "expected an HTTP(S) URL without userinfo or fragment".into())
}

fn valid_token(s: &str) -> bool {
    !s.is_empty() && s.bytes().all(|b| b.is_ascii_graphic())
}

/// Both tools and login talk directly to the configured origins. A redirect must
/// never carry a bearer token, authorization code or refresh token elsewhere.
fn agent(timeout: Duration) -> ureq::Agent {
    ureq::Agent::config_builder()
        .proxy(None)
        .max_redirects(0)
        .max_redirects_will_error(false)
        .http_status_as_error(false)
        .timeout_global(Some(timeout))
        .user_agent(concat!("librestation/", env!("CARGO_PKG_VERSION")))
        .build()
        .into()
}

// Transport errors can include the request URL, including a secret path or query.
fn transport(e: ureq::Error) -> String {
    match e {
        ureq::Error::Timeout(_) => "request timed out",
        ureq::Error::HostNotFound => "host not found",
        ureq::Error::Tls(_) | ureq::Error::Rustls(_) => "TLS error",
        ureq::Error::Io(err) => return format!("connection failed ({:?})", err.kind()),
        ureq::Error::Protocol(_) => "HTTP protocol error",
        _ => "connection failed",
    }
    .into()
}

#[derive(Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Config {
    #[serde(alias = "mcpServers")]
    pub servers: BTreeMap<String, Server>,
}

impl Config {
    fn validate(&self) -> Result<()> {
        for (name, server) in &self.servers {
            server.validate(name)?;
        }
        Ok(())
    }

    pub fn get(&self, name: &str) -> Result<&Server> {
        self.servers
            .get(name)
            .ok_or_else(|| "unknown MCP server".into())
    }
}

#[derive(Clone)]
pub struct Store(pub PathBuf);

impl Default for Store {
    fn default() -> Self {
        Self(
            std::env::var_os("LS_MCP_CONFIG")
                .map(PathBuf::from)
                .unwrap_or_else(|| "/data/librestation/etc/mcp.json".into()),
        )
    }
}

impl Store {
    pub fn read(&self) -> Result<Config> {
        let data = match fs::read(&self.0) {
            Ok(data) => data,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Config::default()),
            Err(e) => return Err(e.to_string()),
        };
        let cfg: Config = serde_json::from_slice(&data).map_err(|e| {
            format!(
                "invalid MCP config at line {}, column {}",
                e.line(),
                e.column()
            )
        })?;
        cfg.validate()?;
        Ok(cfg)
    }

    /// The lock covers read, modification (including any rotating refresh) and
    /// atomic replacement. Readers only see complete, private files.
    pub fn edit<T>(&self, change: impl FnOnce(&mut Config) -> Result<T>) -> Result<T> {
        let io = |e: io::Error| e.to_string();
        let dir = self
            .0
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or(".".as_ref());
        let lock = fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .mode(0o600)
            .open(self.0.with_extension("lock"))
            .map_err(io)?;
        // SAFETY: the live file owns this descriptor until the transaction ends.
        if unsafe { libc::flock(lock.as_raw_fd(), libc::LOCK_EX) } != 0 {
            return Err(io::Error::last_os_error().to_string());
        }
        let mut cfg = self.read()?;
        let result = change(&mut cfg)?;
        cfg.validate()?;
        let mut tmp = tempfile::NamedTempFile::new_in(dir).map_err(io)?;
        serde_json::to_writer_pretty(&mut tmp, &cfg).map_err(|e| e.to_string())?;
        tmp.write_all(b"\n").map_err(io)?;
        tmp.as_file().sync_all().map_err(io)?;
        tmp.persist(&self.0).map_err(|e| io(e.error))?;
        fs::File::open(dir).and_then(|d| d.sync_all()).map_err(io)?;
        Ok(result)
    }
}
