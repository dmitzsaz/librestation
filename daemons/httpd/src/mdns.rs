//! `_librestation._tcp` announcement. An own responder rather than the Avahi that comes with the
//! TIDAL package: finding the station must not depend on that package being installed. The host
//! name is ours alone, so the two never claim the same record.
use mdns_sd::{IfKind, ServiceDaemon, ServiceInfo};
use std::sync::Mutex;

pub const SERVICE: &str = "_librestation._tcp.local.";

/// Dropping it withdraws the announcement.
pub struct Announcer {
    daemon: ServiceDaemon,
    id: String,
    port: u16,
    /// What is announced now.
    full_name: Mutex<Option<String>>,
}

/// A DNS label holds 63 bytes.
fn label(name: &str) -> &str {
    &name[..name.floor_char_boundary(63)]
}

impl Announcer {
    pub fn new(id: &str, port: u16) -> Result<Announcer, crate::Error> {
        let daemon = ServiceDaemon::new()?;
        // Bonjour over Wi-Fi/Ethernet only. IPv4 is what every address in this API uses.
        daemon.disable_interface(IfKind::IPv6)?;
        for tunnel in ["lo", "tailscale0"] {
            daemon.disable_interface(IfKind::Name(tunnel.into()))?;
        }
        Ok(Announcer {
            daemon,
            id: id.into(),
            port,
            full_name: Mutex::new(None),
        })
    }

    /// Announces the station under this name instead of the one before.
    pub fn announce(&self, name: &str) -> Result<(), crate::Error> {
        let name = label(name);
        let txt = [
            ("id", self.id.as_str()),
            ("name", name),
            ("api", "1"),
            ("v", env!("CARGO_PKG_VERSION")),
        ];
        let host = format!("librestation-{}.local.", self.id);
        let info =
            ServiceInfo::new(SERVICE, name, &host, "", self.port, &txt[..])?.enable_addr_auto();
        let mut now = self.full_name.lock().unwrap();
        let next = info.get_fullname().to_owned();
        if let Some(old) = now.take().filter(|old| *old != next) {
            // Its goodbye has to leave first: both names are of the same host.
            let done = self.daemon.unregister(&old)?;
            let _ = done.recv_timeout(std::time::Duration::from_secs(2));
        }
        self.daemon.register(info)?;
        *now = Some(next);
        log::info!("announced as {name:?} ({host})");
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn long_names_are_cut_between_letters() {
        assert_eq!(super::label("Станция"), "Станция");
        let long = "Ж".repeat(40);
        assert_eq!(super::label(&long).len(), 62);
    }
}
