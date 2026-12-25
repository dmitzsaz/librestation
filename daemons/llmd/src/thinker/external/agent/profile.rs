//! One private profile per station. The CLI and the socket worker serialize
//! updates, including the entire read / rotate / persist refresh transaction.
use crate::auth::write_private;
use ls_ipc::{services, socket_path, Client};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::VecDeque;
use std::fs;
use std::io::{self, IsTerminal};
use std::net::SocketAddr;
use std::os::unix::{fs::OpenOptionsExt, io::AsRawFd};
use std::path::{Path, PathBuf};
use std::time::Duration;

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct Device {
    pub addr: SocketAddr,
    pub device_id: u64,
    pub name: String,
}

#[derive(Serialize, Deserialize)]
pub(super) struct Profile {
    pub enabled: bool,
    #[serde(flatten)]
    pub device: Device,
    refresh_token: String,
    #[serde(default)]
    pub processed: VecDeque<u64>,
}

#[derive(Deserialize)]
struct Tokens {
    device_id: u64,
    name: String,
    access_token: String,
    refresh_token: String,
}

pub(super) fn path() -> PathBuf {
    if Path::new("/data/librestation").is_dir() {
        return "/data/librestation/var/agent.json".into();
    }
    let home = std::env::var_os("HOME").unwrap_or_else(|| ".".into());
    PathBuf::from(home).join(".config/librestation/agent.json")
}

fn tailnet(addr: SocketAddr) -> bool {
    addr.port() != 0
        && match addr {
            SocketAddr::V4(a) => matches!(a.ip().octets(), [100, 64..=127, _, _]),
            SocketAddr::V6(a) => {
                a.scope_id() == 0 && a.ip().segments()[..3] == [0xfd7a, 0x115c, 0xa1e0]
            }
        }
}

fn lock(path: &Path) -> Result<fs::File, String> {
    let dir = path.parent().ok_or("missing profile directory")?;
    fs::create_dir_all(dir).map_err(|e| e.to_string())?;
    let file = fs::OpenOptions::new()
        .create(true)
        .append(true)
        .custom_flags(libc::O_NOFOLLOW)
        .mode(0o600)
        .open(path.with_extension("lock"))
        .map_err(|e| e.to_string())?;
    // SAFETY: file owns the fd until the returned guard is dropped.
    if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX) } != 0 {
        return Err(io::Error::last_os_error().to_string());
    }
    Ok(file)
}

impl Profile {
    pub fn load(path: &Path) -> Result<Option<Self>, String> {
        let bytes = match fs::read(path) {
            Ok(b) => b,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(e.to_string()),
        };
        let p: Self = serde_json::from_slice(&bytes).map_err(|_| "invalid agent profile")?;
        if !tailnet(p.device.addr) || p.device.device_id == 0 || p.refresh_token.is_empty() {
            return Err("invalid agent profile".into());
        }
        Ok(Some(p))
    }

    fn save(&self, path: &Path) -> Result<(), String> {
        write_private(path, &serde_json::to_vec(self).map_err(|e| e.to_string())?)
    }

    fn update<T>(path: &Path, f: impl FnOnce(&mut Self) -> Result<T, String>) -> Result<T, String> {
        let _guard = lock(path)?;
        let mut p = Self::load(path)?.ok_or("pair the station first")?;
        let result = f(&mut p)?;
        p.save(path)?;
        Ok(result)
    }
}

impl Device {
    pub fn refresh(&self, path: &Path) -> Result<String, String> {
        Profile::update(path, |p| {
            if !p.enabled || p.device != *self {
                return Err("Agent profile changed".into());
            }
            // The exchange spends the old token. Fail first if nothing can be saved.
            p.save(path)?;
            let t = tokens(
                self.addr,
                "refresh",
                json!({"refresh_token":p.refresh_token}),
            )?;
            if t.device_id != self.device_id {
                return Err("Agent device changed".into());
            }
            p.refresh_token = t.refresh_token;
            Ok(t.access_token)
        })
    }

    pub fn remember(&self, path: &Path, id: u64) -> Result<VecDeque<u64>, String> {
        Profile::update(path, |p| {
            if p.device != *self {
                return Err("Agent profile changed".into());
            }
            p.processed.push_back(id);
            while p.processed.len() > 1024 {
                p.processed.pop_front();
            }
            Ok(p.processed.clone())
        })
    }
}

// Only validated literal tailnet addresses reach here. Never use OpenAI's
// proxy, environment proxies, or follow a redirect carrying a credential.
fn tokens(addr: SocketAddr, endpoint: &str, body: Value) -> Result<Tokens, String> {
    let agent: ureq::Agent = ureq::Agent::config_builder()
        .proxy(None)
        .max_redirects(0)
        .http_status_as_error(false)
        .timeout_global(Some(Duration::from_secs(8)))
        .build()
        .into();
    let mut res = agent
        .post(format!("http://{addr}/v1/{endpoint}"))
        .send_json(body)
        .map_err(|_| format!("Agent {endpoint}: connection failed"))?;
    if res.status() != 200 {
        return Err(format!("Agent {endpoint}: HTTP {}", res.status().as_u16()));
    }
    let invalid = "invalid agent token response";
    let t: Tokens = res
        .body_mut()
        .with_config()
        .limit(16384)
        .read_json()
        .map_err(|_| invalid)?;
    if t.device_id == 0 || t.refresh_token.is_empty() || t.access_token.is_empty() {
        return Err(invalid.into());
    }
    Ok(t)
}

fn pair(path: &Path, addr: SocketAddr, code: &str) -> Result<(), String> {
    if code.is_empty() {
        return Err("need a pairing code".into());
    }
    let _guard = lock(path)?;
    if Profile::load(path)?.is_some_and(|p| p.enabled) {
        return Err("switch to codex before replacing an active pairing".into());
    }
    let t = tokens(addr, "exchange", json!({"code":code}))?;
    Profile {
        enabled: true,
        device: Device {
            addr,
            device_id: t.device_id,
            name: t.name,
        },
        refresh_token: t.refresh_token,
        processed: VecDeque::new(),
    }
    .save(path)
}

pub fn cli(args: &[String]) -> Result<(), String> {
    const USAGE: &str =
        "lsctl thinker pair IP:port   [--code-stdin]  Pair with an agent and select it
lsctl thinker status                         Show the active backend and connection
lsctl thinker use codex                      Return to the built-in Thinker
lsctl thinker use agent                     Resume the paired agent

Use a trusted Tailscale IP:port and a pairing code from your agent.
Use ssh -t for hidden input. Never pass the pairing code as an argument.";
    let args: Vec<_> = args.iter().map(String::as_str).collect();
    let path = path();
    let method = match args.as_slice() {
        [] | ["--help" | "-h"] => {
            println!("{USAGE}");
            return Ok(());
        }
        ["pair", rest @ ..] => {
            let (rest, pipe) = match rest.strip_suffix(&["--code-stdin"]) {
                Some(prefix) => (prefix, true),
                None => (rest, false),
            };
            let [address] = rest else {
                return Err(USAGE.into());
            };
            let addr = address
                .parse()
                .ok()
                .filter(|a| tailnet(*a))
                .ok_or("use a Tailscale IP:port")?;
            eprintln!(
                "Agent at {addr}. Pairing grants anyone who can speak to this station access to the owner's tools."
            );
            let code = match (io::stdin().is_terminal(), pipe) {
                (true, false) => {
                    rpassword::prompt_password("Pairing code: ").map_err(|e| e.to_string())?
                }
                (false, true) => {
                    let mut line = String::new();
                    io::stdin()
                        .read_line(&mut line)
                        .map_err(|e| e.to_string())?;
                    line
                }
                _ => return Err("use ssh -t for hidden input or pipe --code-stdin".into()),
            };
            pair(&path, addr, code.trim())?;
            "thinker.reload"
        }
        ["use", backend @ ("codex" | "agent")] => {
            let enabled = *backend == "agent";
            if enabled || path.exists() {
                Profile::update(&path, |p| {
                    p.enabled = enabled;
                    Ok(())
                })?;
            }
            "thinker.reload"
        }
        ["status"] => "thinker.status",
        _ => return Err(USAGE.into()),
    };
    let client = Client::connect(socket_path(services::LLMD), |_| {}, || {})
        .map_err(|e| format!("llmd unavailable ({e}), saved selection applies at startup"))?;
    let result = client
        .call(method, Value::Null, Duration::from_secs(3))
        .map_err(|e| e.to_string())?;
    println!("{result}");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{BufRead, BufReader, Read, Write};
    use std::net::TcpListener;
    use std::os::unix::fs::PermissionsExt;

    #[test]
    fn only_direct_tailnet_addresses() {
        for addr in [
            "100.64.0.1:8092",
            "100.127.255.255:65535",
            "[fd7a:115c:a1e0::99]:8092",
        ] {
            assert!(tailnet(addr.parse().unwrap()));
        }
        for addr in [
            "127.0.0.1:8092",
            "100.63.255.255:80",
            "100.128.0.0:80",
            "100.65.0.1:0",
            "[fd7a:115c:a1e1::1]:8092",
            "[::1]:8092",
            "[fd7a:115c:a1e0::1%12]:8092",
        ] {
            assert!(!tailnet(addr.parse().unwrap()));
        }
    }

    #[test]
    fn switch_keeps_the_rotated_secret_and_deduplication_across_restart() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("agent.json");
        assert!(Profile::load(&path).unwrap().is_none());
        let p = Profile {
            enabled: true,
            device: Device {
                addr: "100.65.0.1:8092".parse().unwrap(),
                device_id: 9,
                name: "station".into(),
            },
            refresh_token: "one".into(),
            processed: VecDeque::new(),
        };
        p.save(&path).unwrap();
        Profile::update(&path, |p| {
            p.refresh_token = "two".into();
            p.enabled = false;
            Ok(())
        })
        .unwrap();
        p.device.remember(&path, 102).unwrap();
        let loaded = Profile::load(&path).unwrap().unwrap();
        assert_eq!(
            fs::metadata(&path).unwrap().permissions().mode() & 0o777,
            0o600
        );
        assert!(!loaded.enabled);
        assert_eq!(loaded.refresh_token, "two");
        assert!(loaded.processed.contains(&102));
        assert!(loaded.device.refresh(&path).is_err());
    }

    #[test]
    fn the_token_is_not_spent_when_the_profile_cannot_be_saved() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("agent.json");
        let device = Device {
            addr: "100.65.0.1:8092".parse().unwrap(),
            device_id: 9,
            name: "station".into(),
        };
        let profile = Profile {
            enabled: true,
            device: device.clone(),
            refresh_token: "one".into(),
            processed: VecDeque::new(),
        };
        profile.save(&path).unwrap();
        drop(lock(&path).unwrap());
        let access = |mode| {
            fs::set_permissions(temp.path(), fs::Permissions::from_mode(mode)).unwrap();
        };
        access(0o500);
        // Root ignores the mode, and refresh would then go to the network.
        assert!(profile.save(&path).is_err(), "run as a normal user");
        let error = device.refresh(&path).unwrap_err();
        access(0o700);
        assert!(error.contains("agent.json"), "{error}");
    }

    #[test]
    fn no_redirect_or_credential_in_error() {
        let socket = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = socket.local_addr().unwrap();
        let handler = std::thread::spawn(move || {
            let (mut client, _) = socket.accept().unwrap();
            let mut reader = BufReader::new(&client);
            let mut line = String::new();
            reader.read_line(&mut line).unwrap();
            assert!(line.starts_with("POST /v1/refresh "));
            // Closing with unread POST data can reset the socket before the
            // client receives the redirect, depending on packet timing.
            let mut length = None;
            for line in reader.by_ref().lines() {
                let line = line.unwrap();
                if line.is_empty() {
                    break;
                }
                if let Some((name, value)) = line.split_once(':') {
                    if name.eq_ignore_ascii_case("content-length") {
                        length = Some(value.trim().parse::<usize>().unwrap());
                    }
                }
            }
            let mut body = vec![0; length.unwrap()];
            reader.read_exact(&mut body).unwrap();
            write!(client,"HTTP/1.1 307 Temporary Redirect\r\nLocation: http://{addr}/secret\r\nContent-Length: 0\r\nConnection: close\r\n\r\n").unwrap();
        });
        let result = tokens(addr, "refresh", json!({"refresh_token":"private"}));
        handler.join().unwrap();
        assert_eq!(result.err().unwrap(), "Agent refresh: HTTP 307");
    }
}
