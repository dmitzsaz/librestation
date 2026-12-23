use crate::outbox::Outbox;
use crate::{Event, Outgoing, Request, RpcError};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::io::{BufRead, BufReader};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{self, Sender};
use std::sync::{Arc, Mutex};
use std::time::Duration;

type Pending = Arc<Mutex<HashMap<u64, Sender<Result<Value, RpcError>>>>>;

/// Error codes produced locally by the client.
pub mod codes {
    pub const DISCONNECTED: i32 = -32000;
    pub const TIMEOUT: i32 = -32001;
}

/// One connection to a daemon. Events are delivered to the sink given at connect time.
pub struct Client {
    out: Mutex<Outbox>,
    pending: Pending,
    next: AtomicU64,
    alive: Arc<AtomicBool>,
}

impl Client {
    /// Connects and starts the reader thread. `on_event` receives every event; `on_close` is
    /// called once when the connection ends.
    pub fn connect(
        path: impl AsRef<Path>,
        on_event: impl Fn(Event) + Send + 'static,
        on_close: impl FnOnce() + Send + 'static,
    ) -> std::io::Result<Client> {
        let stream = UnixStream::connect(path.as_ref())?;
        let reader = stream.try_clone()?;
        let out = Outbox::new(&stream, "ipc-client-out".into(), Duration::from_secs(2))?;
        let pending: Pending = Arc::new(Mutex::new(HashMap::new()));
        let alive = Arc::new(AtomicBool::new(true));
        let (p, a) = (pending.clone(), alive.clone());
        std::thread::Builder::new()
            .name("ipc-reader".into())
            .spawn(move || {
                for line in BufReader::new(reader).lines() {
                    let Ok(line) = line else { break };
                    if line.trim().is_empty() {
                        continue;
                    }
                    match serde_json::from_str::<Outgoing>(&line) {
                        Ok(Outgoing::Response { id, result, error }) => {
                            if let Some(tx) = p.lock().unwrap().remove(&id) {
                                let r = match error {
                                    Some(e) => Err(e),
                                    None => Ok(result.unwrap_or(Value::Null)),
                                };
                                let _ = tx.send(r);
                            }
                        }
                        Ok(Outgoing::Event(ev)) => on_event(ev),
                        Err(e) => log::warn!("ipc client: bad line: {e}"),
                    }
                }
                a.store(false, Ordering::SeqCst);
                for (_, tx) in p.lock().unwrap().drain() {
                    let _ = tx.send(Err(RpcError::new(codes::DISCONNECTED, "disconnected")));
                }
                on_close();
            })?;
        Ok(Client {
            out: Mutex::new(out),
            pending,
            next: AtomicU64::new(1),
            alive,
        })
    }

    /// Closes the connection now (the reader then reports the close).
    pub fn kill(&self) {
        self.alive.store(false, Ordering::SeqCst);
        self.out.lock().unwrap().kill();
    }

    pub fn is_alive(&self) -> bool {
        self.alive.load(Ordering::SeqCst) && !self.out.lock().unwrap().is_dead()
    }

    /// Queues the line (never blocks). A failed or stalled write closes the connection — the
    /// reader then fails pending calls and reports the close, so a `Link` reconnects.
    fn send_line(&self, req: &Request) -> Result<(), RpcError> {
        let mut line = serde_json::to_string(req)
            .map_err(|e| RpcError::new(RpcError::INTERNAL, e.to_string()))?;
        line.push('\n');
        if self.out.lock().unwrap().send(line.into_bytes()) {
            Ok(())
        } else {
            self.alive.store(false, Ordering::SeqCst);
            Err(RpcError::new(codes::DISCONNECTED, "connection closed"))
        }
    }

    /// Request/response with a timeout.
    pub fn call(&self, method: &str, params: Value, timeout: Duration) -> Result<Value, RpcError> {
        if !self.is_alive() {
            return Err(RpcError::new(codes::DISCONNECTED, "disconnected"));
        }
        let id = self.next.fetch_add(1, Ordering::Relaxed);
        let (tx, rx) = mpsc::channel();
        self.pending.lock().unwrap().insert(id, tx);
        if let Err(e) = self.send_line(&Request {
            id: Some(id),
            method: method.into(),
            params,
        }) {
            self.pending.lock().unwrap().remove(&id);
            return Err(e);
        }
        match rx.recv_timeout(timeout) {
            Ok(r) => r,
            Err(_) => {
                self.pending.lock().unwrap().remove(&id);
                Err(RpcError::new(codes::TIMEOUT, format!("{method}: timeout")))
            }
        }
    }

    /// Fire-and-forget.
    pub fn notify(&self, method: &str, params: Value) -> Result<(), RpcError> {
        self.send_line(&Request {
            id: None,
            method: method.into(),
            params,
        })
    }

    pub fn subscribe(&self, topics: &[&str]) -> Result<Value, RpcError> {
        self.call(
            "subscribe",
            json!({ "topics": topics }),
            Duration::from_secs(2),
        )
    }
}

impl Drop for Client {
    fn drop(&mut self) {
        // Flush queued notifications (bounded by the write timeout), then close.
        self.out.lock().unwrap().close();
    }
}

/// A link's live connection with its generation.
type Live = (u64, Arc<Client>);

/// What a [`Link`] reports to its owner.
#[derive(Debug, Clone)]
pub enum LinkEvent {
    Connected,
    Disconnected,
    Event(Event),
}

/// A self-healing connection to another daemon: reconnects with back-off, re-subscribes after
/// every reconnect and reports state changes. Daemons restart independently, so every
/// inter-daemon dependency goes through a `Link`.
#[derive(Clone)]
pub struct Link {
    name: String,
    /// The live connection and its generation (incremented on every connect).
    current: Arc<Mutex<Option<Live>>>,
}

impl Link {
    /// Starts the background connect loop. `sink` gets a `LinkEvent` mapped through `wrap`.
    pub fn spawn<T: Send + 'static>(
        name: &str,
        path: PathBuf,
        topics: Vec<String>,
        sink: Sender<T>,
        wrap: fn(LinkEvent) -> T,
    ) -> Link {
        let link = Link {
            name: name.to_string(),
            current: Arc::new(Mutex::new(None)),
        };
        let l = link.clone();
        let _ = std::thread::Builder::new()
            .name(format!("link-{name}"))
            .spawn(move || {
                let mut backoff = Duration::from_millis(200);
                let mut generation = 0u64;
                loop {
                    let (closed_tx, closed_rx) = mpsc::channel::<()>();
                    let ev_sink = sink.clone();
                    let conn = Client::connect(
                        &path,
                        move |ev| {
                            let _ = ev_sink.send(wrap(LinkEvent::Event(ev)));
                        },
                        move || {
                            let _ = closed_tx.send(());
                        },
                    );
                    match conn {
                        Ok(client) => {
                            let topics: Vec<&str> = topics.iter().map(String::as_str).collect();
                            if !topics.is_empty() {
                                if let Err(e) = client.subscribe(&topics) {
                                    // Without its subscriptions the link is not healthy: retry.
                                    log::warn!("link {}: subscribe: {e}", l.name);
                                    drop(client);
                                    std::thread::sleep(backoff);
                                    backoff = (backoff * 2).min(Duration::from_secs(5));
                                    continue;
                                }
                            }
                            generation += 1;
                            *l.current.lock().unwrap() = Some((generation, Arc::new(client)));
                            backoff = Duration::from_millis(200);
                            log::info!("link {}: connected", l.name);
                            if sink.send(wrap(LinkEvent::Connected)).is_err() {
                                return;
                            }
                            let _ = closed_rx.recv();
                            *l.current.lock().unwrap() = None;
                            log::info!("link {}: disconnected", l.name);
                            if sink.send(wrap(LinkEvent::Disconnected)).is_err() {
                                return;
                            }
                        }
                        Err(e) => log::debug!("link {}: connect {}: {e}", l.name, path.display()),
                    }
                    std::thread::sleep(backoff);
                    backoff = (backoff * 2).min(Duration::from_secs(5));
                }
            });
        link
    }

    pub fn is_connected(&self) -> bool {
        self.current
            .lock()
            .unwrap()
            .as_ref()
            .is_some_and(|(_, c)| c.is_alive())
    }

    /// Generation of the live connection. State tied to a connection (tokens, leases) should
    /// remember it: `Connected`/`Disconnected` events may be stale by the time they are
    /// handled, the generation is not.
    pub fn generation(&self) -> Option<u64> {
        self.current
            .lock()
            .unwrap()
            .as_ref()
            .filter(|(_, c)| c.is_alive())
            .map(|(g, _)| *g)
    }

    fn client(&self) -> Result<Arc<Client>, RpcError> {
        self.current
            .lock()
            .unwrap()
            .as_ref()
            .map(|(_, c)| c.clone())
            .ok_or_else(|| {
                RpcError::new(codes::DISCONNECTED, format!("{}: not connected", self.name))
            })
    }

    /// Drops connection `generation` (if still current); the link reconnects. For state that
    /// became ambiguous on it, e.g. a request that timed out but may still be applied: the
    /// server cleans up everything the connection owned.
    pub fn reset(&self, generation: u64) {
        if let Some((g, c)) = self.current.lock().unwrap().as_ref() {
            if *g == generation {
                log::warn!("link {}: dropping connection {g}", self.name);
                c.kill();
            }
        }
    }

    /// Like [`Link::call`], but only on connection `generation` (fails if it was replaced).
    pub fn call_on(&self, generation: u64, method: &str, params: Value) -> Result<Value, RpcError> {
        self.call_on_timeout(generation, method, params, Duration::from_secs(2))
    }

    /// Like `call_on`, with the time remaining in the caller's budget.
    pub fn call_on_timeout(
        &self,
        generation: u64,
        method: &str,
        params: Value,
        timeout: Duration,
    ) -> Result<Value, RpcError> {
        let c = match self.current.lock().unwrap().as_ref() {
            Some((g, c)) if *g == generation => c.clone(),
            _ => {
                return Err(RpcError::new(
                    codes::DISCONNECTED,
                    format!("{}: connection {generation} is gone", self.name),
                ))
            }
        };
        c.call(method, params, timeout)
    }

    pub fn call(&self, method: &str, params: Value) -> Result<Value, RpcError> {
        self.client()?.call(method, params, Duration::from_secs(2))
    }

    /// Like [`Link::call`] with a caller-chosen timeout (slow methods such as `music.*`).
    pub fn call_timeout(
        &self,
        method: &str,
        params: Value,
        timeout: Duration,
    ) -> Result<Value, RpcError> {
        self.client()?.call(method, params, timeout)
    }

    pub fn notify(&self, method: &str, params: Value) -> Result<(), RpcError> {
        self.client()?.notify(method, params)
    }
}
