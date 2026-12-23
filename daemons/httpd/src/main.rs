//! `ls-httpd` — the station's API for apps on the local network.
//!
//! REST under `/api/v1` plus one WebSocket with live state, on top of the daemons' Unix sockets
//! (the same calls `lsctl` makes). Announced over mDNS as `_librestation._tcp`, so an app finds
//! the station by itself. The Bluetooth path is the same server: the app reaches
//! `127.0.0.1:<port>` through the SSH tunnel of `ls-bled`.
//!
//! The default listener is loopback-only. LAN access is opt-in and unauthenticated.
//! Anyone on an enabled local network controls the speaker. What is still refused is everything that is not on it: peers with
//! public addresses, and web pages in a browser on the network (cross-origin requests and DNS
//! rebinding). SSH keys, tokens and passwords are never served.
//!
//! Usage: `ls-httpd [--config httpd.json]`. Documentation: `daemons/httpd/HTTP.md`.

mod api;
mod frames;
mod mdns;
mod name;
mod settings;
mod state;
mod system;

use serde::Deserialize;
use std::sync::Arc;

#[derive(Debug, Clone, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Config {
    pub listen: std::net::SocketAddr,
    /// Name shown in apps and in mDNS while Bluetooth has none.
    pub name: String,
    pub mdns: bool,
}

impl Default for Config {
    fn default() -> Self {
        Config {
            listen: ([127, 0, 0, 1], 8484).into(),
            name: "LibreStation".into(),
            mdns: false,
        }
    }
}

type Error = Box<dyn std::error::Error + Send + Sync>;

fn config() -> Result<Config, Error> {
    let args: Vec<_> = std::env::args().skip(1).collect();
    match args.iter().map(String::as_str).collect::<Vec<_>>()[..] {
        [] => Ok(Config::default()),
        ["--config", path] => {
            let text = std::fs::read(path).map_err(|e| format!("{path}: {e}"))?;
            Ok(serde_json::from_slice(&text).map_err(|e| format!("{path}: {e}"))?)
        }
        _ => Err("usage: ls-httpd [--config httpd.json]".into()),
    }
}

fn run() -> Result<(), Error> {
    let cfg = config()?;
    let id = system::station_id();
    let station = state::Station::start();
    let name = Arc::new(name::Name::new(&cfg.name, station.clone()));
    let app = Arc::new(api::App {
        name: name.clone(),
        station,
        id: id.clone(),
    });
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        // Handlers wait for daemons on these threads: music searches take seconds.
        .max_blocking_threads(24)
        .build()?;
    rt.block_on(async {
        let listener = tokio::net::TcpListener::bind(cfg.listen).await?;
        let addr = listener.local_addr()?;
        log::info!("listening on http://{addr}/api/v1");
        if cfg.mdns && !addr.ip().is_loopback() {
            let announced = mdns::Announcer::new(&id, addr.port()).and_then(|m| {
                m.announce(&name.get())?;
                Ok(name.mdns.set(m))
            });
            if let Err(e) = announced {
                log::error!("mDNS: {e}; apps must be given the address by hand");
            }
        }
        // Bluetooth may come up later, and others may rename the station.
        std::thread::spawn(move || loop {
            std::thread::sleep(std::time::Duration::from_secs(60));
            name.refresh();
        });
        let service =
            api::router(app).into_make_service_with_connect_info::<std::net::SocketAddr>();
        axum::serve(listener, service).await?;
        Ok(())
    })
}

fn main() {
    ls_ipc::init_logging("httpd");
    if let Err(e) = run() {
        log::error!("{e}");
        std::process::exit(1);
    }
}
