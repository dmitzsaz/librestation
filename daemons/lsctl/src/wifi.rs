//! One-shot client for Orion's wpa_supplicant. S40wifi loads its profiles,
//! dhcpcd handles addresses. The control socket keeps passphrases out of argv.
use std::io::{self, IsTerminal};
use std::os::unix::net::UnixDatagram;
use std::time::Duration;

type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;

const HELP: &str = "\
lsctl wifi [status | list | scan]
lsctl wifi connect SSID [--open | --password-stdin]
lsctl wifi save SSID [--open | --password-stdin]
lsctl wifi forget SSID

Connect saves and prefers this network. It requests reassociation immediately
and may disconnect SSH. Save only adds the network for automatic connection.
Saved networks reuse their credentials. New WPA2/WPA3 networks prompt privately.
For scripts pipe one password line with --password-stdin. Use --open for open Wi-Fi.";

struct Wpa(UnixDatagram);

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

    fn scan(&self) -> Result<()> {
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
        println!(" dBm   MHz  SSID / Security");
        for line in self.call("SCAN_RESULTS")?.lines().skip(1) {
            let fields: Vec<_> = line.split('\t').collect();
            if let [_, freq, signal, flags, name] = fields.as_slice() {
                println!("{signal:>4} {freq:>5}  {:?}  {flags}", ssid(name));
            }
        }
        Ok(())
    }

    fn networks(&self) -> Result<Vec<Network>> {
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

    fn run(&self, op: &str, args: &[String]) -> Result<()> {
        if op == "status" {
            for line in self.call("STATUS")?.lines() {
                if let Some((key, value)) = line.split_once('=') {
                    match key {
                        "ssid" => println!("ssid={:?}", ssid(value)),
                        "wpa_state" | "ip_address" | "freq" | "key_mgmt" => println!("{line}"),
                        _ => {}
                    }
                }
            }
            return Ok(());
        }
        if op == "scan" {
            return self.scan();
        }
        let networks = self.networks()?;
        if op == "list" {
            println!(" ID  Priority  SSID");
            for n in networks {
                println!("{:>3}  {:>8}  {:?} {}", n.id, n.priority, n.name, n.flags);
            }
            return Ok(());
        }
        self.edit(op, &args[1], args.get(2).map(String::as_str), &networks)
    }

    fn edit(&self, op: &str, name: &str, option: Option<&str>, networks: &[Network]) -> Result<()> {
        if !(1..=32).contains(&name.len()) {
            return Err("SSID must be 1–32 bytes".into());
        }
        let mut matches = networks.iter().filter(|n| n.name == name);
        let saved = matches.next();
        if matches.next().is_some() {
            return Err("ambiguous SSID, use wpa_cli with a network ID".into());
        }
        // SELECT_NETWORK disables other profiles. Instead give the requested
        // network first choice and let the supplicant use any available one.
        let connect = op == "connect";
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
            if option.is_some() {
                return Err("already saved, omit the option or forget this network first".into());
            }
            let id = n.id;
            if op == "forget" {
                if n.flags.contains("[CURRENT]") {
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
        } else if op == "forget" {
            return Err("unknown network".into());
        } else {
            self.add(name, password(option)?, priority)?;
        }
        if connect && saved.is_some_and(|n| n.flags.contains("[CURRENT]")) {
            println!("{name:?} is already current");
        } else if connect {
            // Save first, since reassociation may immediately drop SSH.
            self.ok("REASSOCIATE")
                .map_err(|e| format!("network saved, connection request failed: {e}"))?;
            println!("Saved {name:?}, connection requested");
        } else {
            println!(
                "{} {name:?}",
                if op == "forget" { "Forgot" } else { "Saved" }
            );
        }
        Ok(())
    }
}

struct Network {
    id: u32,
    name: String,
    priority: i32,
    flags: String,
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

fn password(option: Option<&str>) -> Result<Option<String>> {
    let pass = match option {
        Some("--open") => return Ok(None),
        Some("--password-stdin") if !io::stdin().is_terminal() => {
            let mut line = String::new();
            io::stdin().read_line(&mut line)?;
            line.trim_end_matches(['\r', '\n']).to_owned()
        }
        None if io::stdin().is_terminal() => rpassword::prompt_password("Wi-Fi password: ")?,
        _ => return Err("use a terminal, pipe --password-stdin or specify --open".into()),
    };
    if !(8..=63).contains(&pass.len()) || pass.chars().any(char::is_control) {
        return Err("WPA passphrase must be 8–63 bytes without control characters".into());
    }
    Ok(Some(pass))
}

pub fn run(args: &[String]) -> Result<()> {
    let op = args.first().map_or("status", String::as_str);
    let write = match (op, args.len()) {
        ("--help" | "-h" | "help", 1) => {
            println!("{HELP}");
            return Ok(());
        }
        ("status", 0 | 1) | ("list" | "scan", 1) => false,
        ("connect" | "save" | "forget", 2) => true,
        ("connect" | "save", 3) if matches!(args[2].as_str(), "--open" | "--password-stdin") => {
            true
        }
        _ => return Err(HELP.into()),
    };
    let socket = open(write)?;
    socket.set_read_timeout(Some(Duration::from_secs(if op == "scan" { 15 } else { 3 })))?;
    socket.set_write_timeout(Some(Duration::from_secs(3)))?;
    socket.connect("/var/run/wpa_supplicant/wlan0")?;
    Wpa(socket).run(op, args)
}

#[cfg(target_os = "linux")]
fn open(write: bool) -> io::Result<UnixDatagram> {
    use std::os::linux::net::SocketAddrExt;
    use std::os::unix::net::SocketAddr;
    // One writer at a time. Abstract sockets vanish even on Ctrl-C or a lost SSH link.
    let id = if write { 0 } else { std::process::id() };
    UnixDatagram::bind_addr(&SocketAddr::from_abstract_name(format!("lsctl-wifi-{id}"))?)
}

#[cfg(not(target_os = "linux"))]
fn open(_: bool) -> io::Result<UnixDatagram> {
    Err(io::Error::other("run lsctl wifi on the station"))
}

#[cfg(test)]
mod tests;
