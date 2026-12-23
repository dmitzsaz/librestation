//! What the station is called: its Bluetooth name, which is also what phones show when pairing.
//! Without Bluetooth it is `name` of the configuration.
use crate::{mdns::Announcer, state::Station};
use ls_ipc::{RpcError, RpcResult};
use serde_json::json;
use std::io::Read;
use std::process::{Command, Stdio};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

pub struct Name {
    fallback: String,
    now: Mutex<String>,
    station: Station,
    pub mdns: OnceLock<Announcer>,
}

/// `Alias: Kitchen` in the output of `bluetoothctl show`.
fn alias(text: &str) -> Option<&str> {
    let name = text
        .lines()
        .find_map(|l| l.trim().strip_prefix("Alias:"))?
        .trim();
    (!name.is_empty()).then_some(name)
}

/// It waits for a bluetoothd that is away, and with its own `--timeout` always to the end of it.
fn bluetoothctl(args: &[&str]) -> Option<String> {
    let mut child = Command::new("bluetoothctl")
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .ok()?;
    let end = Instant::now() + Duration::from_secs(3);
    while child.try_wait().ok()?.is_none() {
        if Instant::now() > end {
            let _ = child.kill();
            let _ = child.wait();
            return None;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    // What it prints fits into the pipe.
    let mut text = String::new();
    child.stdout.take()?.read_to_string(&mut text).ok()?;
    Some(text)
}

impl Name {
    pub fn new(fallback: &str, station: Station) -> Name {
        let name = Name {
            fallback: fallback.into(),
            now: Mutex::default(),
            station,
            mdns: OnceLock::new(),
        };
        name.refresh();
        name
    }

    pub fn get(&self) -> String {
        self.now.lock().unwrap().clone()
    }

    /// Reads the name again; everyone hears of a new one.
    pub fn refresh(&self) {
        let mut now = self.now.lock().unwrap();
        let read = bluetoothctl(&["show"]).and_then(|t| alias(&t).map(str::to_owned));
        let next = match read {
            Some(name) => name,
            None if now.is_empty() => self.fallback.clone(),
            None => return, // Bluetooth is restarting
        };
        if *now == next {
            return;
        }
        *now = next;
        self.station.set_name(&now);
        if let Some(m) = self.mdns.get() {
            if let Err(e) = m.announce(&now) {
                log::error!("mDNS: {e}");
            }
        }
    }

    pub fn set(&self, name: &str) -> RpcResult {
        let name = name.trim();
        if !valid(name) {
            return Err(RpcError::bad_params("a name takes 1–60 bytes of text"));
        }
        bluetoothctl(&["system-alias", name]);
        self.refresh();
        // Its exit code does not tell whether bluetoothd took the name.
        if self.get() != name {
            return Err(RpcError::refused("Bluetooth did not take the name"));
        }
        Ok(json!({ "name": name }))
    }
}

/// `-` would be an option of bluetoothctl.
fn valid(name: &str) -> bool {
    (1..=60).contains(&name.len()) && !name.starts_with('-') && !name.chars().any(char::is_control)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_what_bluetoothctl_prints() {
        let text =
            "Controller 60:3D (public)\n\tName: host\n\tAlias: Яндекс Станция 3\n\tClass: 0x0\n";
        assert_eq!(alias(text), Some("Яндекс Станция 3"));
        assert_eq!(alias("No default controller available\n"), None);
        assert!(valid("Кухня"));
        assert!(!valid("--help") && !valid("") && !valid("a\nb"));
    }
}
