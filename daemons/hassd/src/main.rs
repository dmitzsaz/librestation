//! One authenticated, bidirectional WebSocket. HA connects to the station. No HA
//! credentials on the device, no external broker, no network access to arbitrary IPC.
mod station;
mod wire;

use base64::{engine::general_purpose::STANDARD, Engine};
use ls_ipc::{services, socket_path, RpcError, Server, ServerMsg};
use ring::{
    digest,
    rand::{SecureRandom, SystemRandom},
};
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::sync::{mpsc, Arc, Mutex};
use tokio::sync::{mpsc as async_mpsc, watch};
use tokio_rustls::{
    rustls::{pki_types::PrivatePkcs8KeyDer, ServerConfig},
    TlsAcceptor,
};

type Error = Box<dyn std::error::Error + Send + Sync>;

#[derive(Serialize, Deserialize)]
struct Config {
    listen: std::net::SocketAddr,
    cert: String,
    key: String,
    token: String,
}

impl Config {
    fn load(path: &str, pair: bool) -> Result<Self, Error> {
        if pair && !std::path::Path::new(path).exists() {
            let identity = rcgen::generate_simple_self_signed(vec!["librestation.local".into()])?;
            let mut secret = [0; 32];
            SystemRandom::new()
                .fill(&mut secret)
                .map_err(|_| "random source unavailable")?;
            let cfg = Self {
                listen: "0.0.0.0:9231".parse()?,
                cert: STANDARD.encode(identity.cert.der()),
                key: STANDARD.encode(identity.signing_key.serialize_der()),
                token: STANDARD.encode(secret),
            };
            let mut f = OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(0o600)
                .open(path)?;
            f.write_all(&serde_json::to_vec_pretty(&cfg)?)?;
            f.sync_all()?;
        }
        let cfg: Self = serde_json::from_slice(&fs::read(path)?)?;
        if STANDARD.decode(&cfg.token)?.len() != 32 {
            return Err("invalid pairing token".into());
        }
        Ok(cfg)
    }

    fn tls(&self) -> Result<TlsAcceptor, Error> {
        let cert = STANDARD.decode(&self.cert)?;
        let key = PrivatePkcs8KeyDer::from(STANDARD.decode(&self.key)?);
        let cfg = ServerConfig::builder()
            .with_no_client_auth()
            .with_single_cert(vec![cert.into()], key.into())?;
        Ok(TlsAcceptor::from(Arc::new(cfg)))
    }
}

struct Voice {
    client: u64,
    request: ls_ipc::Request,
    deadline: std::time::Instant,
}

type Peer = Arc<Mutex<Option<async_mpsc::Sender<Voice>>>>;

fn main() -> Result<(), Error> {
    ls_ipc::init_logging("hassd");
    let args: Vec<_> = std::env::args().skip(1).collect();
    let pair = args.first().is_some_and(|s| s == "pair");
    let path = args
        .windows(2)
        .find(|a| a[0] == "--config")
        .map_or("/data/librestation/etc/hassd.json", |a| &a[1]);
    let cfg = Config::load(path, pair)?;
    let tls = cfg.tls()?;
    if pair {
        let fp = digest::digest(&digest::SHA256, &STANDARD.decode(&cfg.cert)?);
        println!("{}.{}", STANDARD.encode(fp.as_ref()), cfg.token);
        return Ok(());
    }

    let (tx, rx) = mpsc::channel();
    let api = Server::bind(socket_path(services::HASSD), tx, |m| m)?;
    fs::set_permissions(api.path(), fs::Permissions::from_mode(0o600))?;
    let (state_tx, state) = watch::channel(json!({}));
    let station = station::Station::start(state_tx);
    let peer = Peer::default();
    let bridge = wire::Bridge {
        api: api.clone(),
        peer: peer.clone(),
        station,
        state,
        token: cfg.token,
    };
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    let listener = std::net::TcpListener::bind(cfg.listen)?;
    listener.set_nonblocking(true)?;
    std::thread::Builder::new()
        .name("hass-ws".into())
        .spawn(move || {
            if let Err(e) = runtime.block_on(bridge.listen(listener, tls)) {
                log::error!("listener: {e}");
                std::process::exit(1);
            }
        })?;
    log::info!("ready on {}", cfg.listen);
    for msg in rx {
        let ServerMsg::Request { client, req } = msg else {
            continue;
        };
        let id = req.id;
        let guard = peer.lock().unwrap();
        let reply = match req.method.as_str() {
            "hass.status" => {
                Ok(json!({"connected":guard.as_ref().is_some_and(|s| !s.is_closed())}))
            }
            "hass.list" | "hass.control" => {
                let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
                match &*guard {
                    Some(tx)
                        if tx
                            .try_send(Voice {
                                client,
                                request: req,
                                deadline,
                            })
                            .is_ok() =>
                    {
                        continue
                    }
                    Some(_) => Err(RpcError::refused("Home Assistant busy")),
                    None => Err(RpcError::refused("Home Assistant disconnected")),
                }
            }
            _ => Err(RpcError::no_method(&req.method)),
        };
        api.reply(client, id, reply);
    }
    Ok(())
}
