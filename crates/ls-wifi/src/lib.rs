//! One-shot client for Orion's wpa_supplicant, shared by `lsctl wifi` and `ls-httpd`.
//! S40wifi loads its profiles, dhcpcd handles addresses. The control socket keeps passphrases
//! out of argv.
use serde::Serialize;
use std::io;
use std::os::unix::net::UnixDatagram;
use std::time::Duration;

pub type Error = Box<dyn std::error::Error + Send + Sync>;
pub type Result<T> = std::result::Result<T, Error>;

/// A change of the saved networks.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Op {
    /// Add the network for automatic connection, below the others.
    Save,
    /// Save it, prefer it over the others and reassociate now (may drop the caller's link).
    Connect,
    Forget,
}

/// What [`Wpa::edit`] did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Done {
    Saved,
    /// Saved and reassociation requested; [`Wpa::status`] tells how it went.
    Connecting,
    /// `Connect` to the network already in use.
    Current,
    Forgotten,
}

/// Credentials of a network that is not saved yet.
pub enum Secret<'a> {
    /// Given up front (`None` = open network). Refused for a network that is already saved.
    Given(Option<String>),
    /// Asked for only when the network is new.
    Ask(&'a dyn Fn() -> Result<Option<String>>),
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct Status {
    /// `wpa_state`, e.g. `COMPLETED`, `SCANNING`, `4WAY_HANDSHAKE`.
    pub state: String,
    pub ssid: Option<String>,
    pub ip: Option<String>,
    pub freq: Option<u32>,
    pub key_mgmt: Option<String>,
    /// dBm of the current link.
    pub signal: Option<i32>,
}

/// One access point of a scan.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Ap {
    pub ssid: String,
    pub signal: i32,
    pub freq: u32,
    pub flags: String,
}

/// A saved network.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Network {
    pub id: u32,
    #[serde(rename = "ssid")]
    pub name: String,
    pub priority: i32,
    pub flags: String,
}

impl Network {
    pub fn current(&self) -> bool {
        self.flags.contains("[CURRENT]")
    }
}

pub struct Wpa(UnixDatagram);

impl Wpa {
    fn recv(&self) -> Result<String> {
        let mut buf = [0; 65536];
        let n = self.0.recv(&mut buf)?;
        Ok(String::from_utf8_lossy(&buf[..n])
            .trim_end_matches('\n')
            .into())
    }

    fn call(&self, command: &str) -> Result<String> {
        self.0.send(command.as_bytes())?;
        loop {
            let reply = self.recv()?;
            if reply.starts_with('<') {
                continue; // unsolicited event while attached for SCAN
            }
            if (reply.starts_with("FAIL") && reply != "FAIL-BUSY") || reply.starts_with("UNKNOWN") {
                let op = command.split(' ').next().unwrap();
                return Err(format!("wpa_supplicant rejected {op}").into());
            }
            return Ok(reply);
        }
    }

    fn ok(&self, command: &str) -> Result<()> {
        if self.call(command)? != "OK" {
            return Err("unexpected wpa_supplicant reply".into());
        }
        Ok(())
    }

    fn save(&self) -> Result<()> {
        self.ok("SAVE_CONFIG")?;
        // S40wifi uses one of these paths. SAVE_CONFIG can replace the file
        // with mode 0644 on Orion, exposing stored passphrases to local users.
        #[cfg(not(test))]
        {
            use std::fs::{set_permissions, Permissions};
            use std::os::unix::fs::PermissionsExt;
            let file = if std::path::Path::new("/bkupgrade").is_dir() {
                "/bkupgrade/data/wpa_supplicant.conf"
            } else {
                "/data/wpa_supplicant.conf"
            };
            if let Err(e) = set_permissions(file, Permissions::from_mode(0o600)) {
                eprintln!("warning: saved but could not restrict {file} to root: {e}");
            }
        }
        Ok(())
    }

    pub fn scan(&self) -> Result<Vec<Ap>> {
        self.ok("ATTACH")?;
        let wait = || -> Result<()> {
            // A plain SCAN can make Orion roam and drop SSH. Just list BSSs.
            match self.call("SCAN TYPE=ONLY")?.as_str() {
                "OK" | "FAIL-BUSY" => {}
                _ => return Err("cannot scan".into()),
            }
            loop {
                let event = self.recv()?;
                if event.contains(">CTRL-EVENT-SCAN-RESULTS") {
                    return Ok(());
                }
                if event.contains(">CTRL-EVENT-SCAN-FAILED") {
                    return Err("scan failed".into());
                }
            }
        };
        let result = wait();
        self.ok("DETACH")?;
        result?;
        let mut all = Vec::new();
        for line in self.call("SCAN_RESULTS")?.lines().skip(1) {
            let fields: Vec<_> = line.split('\t').collect();
            if let [_, freq, signal, flags, name] = fields.as_slice() {
                all.push(Ap {
                    ssid: ssid(name),
                    signal: signal.parse().unwrap_or(-100),
                    freq: freq.parse().unwrap_or(0),
                    flags: flags.to_string(),
                });
            }
        }
        Ok(all)
    }

    pub fn status(&self) -> Result<Status> {
        let mut st = Status::default();
        for line in self.call("STATUS")?.lines() {
            let Some((key, value)) = line.split_once('=') else {
                continue;
            };
            match key {
                "wpa_state" => st.state = value.into(),
                "ssid" => st.ssid = Some(ssid(value)),
                "ip_address" => st.ip = Some(value.into()),
                "freq" => st.freq = value.parse().ok(),
                "key_mgmt" => st.key_mgmt = Some(value.into()),
                _ => {}
            }
        }
        // Not every driver answers; the status is useful without it.
        st.signal = self.call("SIGNAL_POLL").ok().and_then(|r| {
            r.lines()
                .find_map(|l| l.strip_prefix("RSSI=")?.parse().ok())
        });
        Ok(st)
    }

    pub fn networks(&self) -> Result<Vec<Network>> {
        let mut all = Vec::new();
        let mut query = "LIST_NETWORKS".to_owned();
        loop {
            let reply = self.call(&query)?;
            let before = all.len();
            for line in reply.lines().skip(1) {
                let fields: Vec<_> = line.split('\t').collect();
                let [id, name, _, flags] = fields.as_slice() else {
                    return Err("invalid network list".into());
                };
                let id = id.parse()?;
                if all.last().is_some_and(|n: &Network| n.id >= id) {
                    return Err("invalid network list order".into());
                }
                let priority = self.call(&format!("GET_NETWORK {id} priority"))?.parse()?;
                all.push(Network {
                    id,
                    name: ssid(name),
                    priority,
                    flags: flags.to_string(),
                });
                query = format!("LIST_NETWORKS LAST_ID={id}");
            }
            if all.len() == before {
                return Ok(all);
            }
        }
    }

    fn add(&self, name: &str, password: Option<String>, priority: i32) -> Result<()> {
        let id: u32 = self.call("ADD_NETWORK")?.parse()?;
        let set = |key, value: &str| self.ok(&format!("SET_NETWORK {id} {key} {value}"));
        let configure = || -> Result<()> {
            use std::fmt::Write;
            let mut hex = String::new();
            for byte in name.bytes() {
                write!(hex, "{byte:02x}")?;
            }
            set("ssid", &hex)?;
            set("scan_ssid", "1")?;
            if let Some(pass) = password {
                // Same WPA2/WPA3 transition mode and optional PMF as stock Orion.
                set("key_mgmt", "WPA-PSK SAE")?;
                set("ieee80211w", "1")?;
                set("psk", &format!("\"{pass}\""))?;
            } else {
                set("key_mgmt", "NONE")?;
            }
            set("priority", &priority.to_string())?;
            self.ok(&format!("ENABLE_NETWORK {id} no-connect"))?;
            self.save()
        };
        configure().inspect_err(|_| {
            let _ = self.ok(&format!("REMOVE_NETWORK {id}")); // incomplete profile
        })
    }

    pub fn edit(&self, op: Op, name: &str, secret: Secret) -> Result<Done> {
        if !(1..=32).contains(&name.len()) {
            return Err("SSID must be 1–32 bytes".into());
        }
        let networks = self.networks()?;
        let mut matches = networks.iter().filter(|n| n.name == name);
        let saved = matches.next();
        if matches.next().is_some() {
            return Err("ambiguous SSID, use wpa_cli with a network ID".into());
        }
        // SELECT_NETWORK disables other profiles. Instead give the requested
        // network first choice and let the supplicant use any available one.
        let connect = op == Op::Connect;
        let priorities = networks
            .iter()
            .filter(|n| n.name != name)
            .map(|n| n.priority);
        let priority = if connect {
            priorities.max().map_or(0, |p| p.saturating_add(1))
        } else {
            priorities.min().map_or(0, |p| p.saturating_sub(1))
        };
        if let Some(n) = saved {
            if op != Op::Forget && matches!(secret, Secret::Given(_)) {
                return Err("already saved, omit the option or forget this network first".into());
            }
            let id = n.id;
            if op == Op::Forget {
                if n.current() {
                    return Err("cannot forget the active network".into());
                }
                self.ok(&format!("REMOVE_NETWORK {id}"))?;
            } else {
                if connect && n.priority < priority && networks.len() > 1 {
                    self.ok(&format!("SET_NETWORK {id} priority {priority}"))?;
                }
                if n.flags.contains("[DISABLED]") {
                    self.ok(&format!("ENABLE_NETWORK {id} no-connect"))?;
                }
            }
            self.save()?;
        } else if op == Op::Forget {
            return Err("unknown network".into());
        } else {
            let pass = match secret {
                Secret::Given(p) => p,
                Secret::Ask(ask) => ask()?,
            };
            if let Some(p) = &pass {
                check_passphrase(p)?;
            }
            self.add(name, pass, priority)?;
        }
        if op == Op::Forget {
            return Ok(Done::Forgotten);
        }
        if !connect {
            return Ok(Done::Saved);
        }
        if saved.is_some_and(Network::current) {
            return Ok(Done::Current);
        }
        // Saved first, since reassociation may immediately drop the caller's link.
        self.ok("REASSOCIATE")
            .map_err(|e| format!("network saved, connection request failed: {e}"))?;
        Ok(Done::Connecting)
    }

    /// Connects to the control socket. `write` takes the machine-wide editing lock, so two
    /// tools never interleave their changes; `timeout` bounds every reply (scans take a while).
    pub fn open(write: bool, timeout: Duration) -> Result<Wpa> {
        let socket = open(write)?;
        socket.set_read_timeout(Some(timeout))?;
        socket.set_write_timeout(Some(Duration::from_secs(3)))?;
        socket.connect("/var/run/wpa_supplicant/wlan0")?;
        Ok(Wpa(socket))
    }
}

// wpa_supplicant escapes even UTF-8 bytes in SSIDs with printf_encode.
fn ssid(encoded: &str) -> String {
    let mut bytes = encoded.bytes();
    let mut out = Vec::new();
    while let Some(c) = bytes.next() {
        if c != b'\\' {
            out.push(c);
            continue;
        }
        out.push(match bytes.next() {
            Some(b'x') => {
                let hex = bytes.by_ref().take(2).map(char::from).collect::<String>();
                u8::from_str_radix(&hex, 16).unwrap_or(b'?')
            }
            Some(b'n') => b'\n',
            Some(b'r') => b'\r',
            Some(b't') => b'\t',
            Some(b'e') => 27,
            Some(b) => b,
            None => b'\\',
        });
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn check_passphrase(pass: &str) -> Result<()> {
    if !(8..=63).contains(&pass.len()) || pass.chars().any(char::is_control) {
        return Err("WPA passphrase must be 8–63 bytes without control characters".into());
    }
    Ok(())
}

#[cfg(target_os = "linux")]
fn open(write: bool) -> io::Result<UnixDatagram> {
    use std::os::linux::net::SocketAddrExt;
    use std::os::unix::net::SocketAddr;
    use std::sync::atomic::{AtomicU32, Ordering};
    static READERS: AtomicU32 = AtomicU32::new(0);
    // One writer at a time. Abstract sockets vanish even on Ctrl-C or a lost SSH link.
    let name = if write {
        "lsctl-wifi-0".to_owned()
    } else {
        let n = READERS.fetch_add(1, Ordering::Relaxed);
        format!("lsctl-wifi-{}-{n}", std::process::id())
    };
    UnixDatagram::bind_addr(&SocketAddr::from_abstract_name(name)?)
}

#[cfg(not(target_os = "linux"))]
fn open(_: bool) -> io::Result<UnixDatagram> {
    Err(io::Error::other("Wi-Fi is managed on the station only"))
}

#[cfg(test)]
mod tests;
