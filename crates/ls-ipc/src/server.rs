use crate::outbox::Outbox;
use crate::{Event, Outgoing, Request, RpcError, RpcResult};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::io::{BufRead, BufReader};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::Sender;
use std::sync::{Arc, Mutex};
use std::time::Duration;

pub type ClientId = u64;

/// What the server hands to the daemon's main loop.
#[derive(Debug)]
pub enum ServerMsg {
    Connected(ClientId),
    /// A request the daemon must answer with [`Server::reply`] (unless `id` is `None`).
    Request {
        client: ClientId,
        req: Request,
    },
    Disconnected(ClientId),
}

struct ClientSlot {
    out: Outbox,
    topics: std::collections::BTreeSet<String>,
}

/// Cheap, clonable handle to a listening socket and its connected clients.
#[derive(Clone)]
pub struct Server {
    inner: Arc<Inner>,
}

struct Inner {
    path: PathBuf,
    _lock: std::fs::File,
    clients: Mutex<HashMap<ClientId, ClientSlot>>,
    next: AtomicU64,
}

/// A client whose writes block longer than this is dropped (writes happen on the client's own
/// writer thread; the daemon only queues).
const WRITE_TIMEOUT: Duration = Duration::from_millis(500);

impl Server {
    /// Binds `path` (removing a stale socket) and starts the accept thread. Every message is
    /// passed through `wrap` into the daemon's own channel, so a daemon can multiplex several
    /// servers, timers and hardware threads on one `Receiver`.
    pub fn bind<T: Send + 'static>(
        path: impl AsRef<Path>,
        tx: Sender<T>,
        wrap: fn(ServerMsg) -> T,
    ) -> std::io::Result<Server> {
        let path = path.as_ref().to_path_buf();
        let (listener, lock) = crate::listen(&path)?;
        let server = Server {
            inner: Arc::new(Inner {
                path,
                _lock: lock,
                clients: Mutex::new(HashMap::new()),
                next: AtomicU64::new(1),
            }),
        };
        let s = server.clone();
        std::thread::Builder::new()
            .name("ipc-accept".into())
            .spawn(move || {
                for conn in listener.incoming() {
                    match conn {
                        Ok(stream) => s.add_client(stream, tx.clone(), wrap),
                        Err(e) => log::warn!("accept on {}: {e}", s.inner.path.display()),
                    }
                }
            })?;
        Ok(server)
    }

    fn add_client<T: Send + 'static>(
        &self,
        stream: UnixStream,
        tx: Sender<T>,
        wrap: fn(ServerMsg) -> T,
    ) {
        let id = self.inner.next.fetch_add(1, Ordering::Relaxed);
        let out = match Outbox::new(&stream, format!("ipc-out-{id}"), WRITE_TIMEOUT) {
            Ok(o) => o,
            Err(e) => {
                log::warn!("ipc: client {id}: {e}");
                return;
            }
        };
        self.inner.clients.lock().unwrap().insert(
            id,
            ClientSlot {
                out,
                topics: Default::default(),
            },
        );
        if tx.send(wrap(ServerMsg::Connected(id))).is_err() {
            return;
        }
        let s = self.clone();
        let _ = std::thread::Builder::new()
            .name(format!("ipc-client-{id}"))
            .spawn(move || {
                let reader = BufReader::new(stream);
                for line in reader.lines() {
                    let Ok(line) = line else { break };
                    let line = line.trim();
                    if line.is_empty() {
                        continue;
                    }
                    match serde_json::from_str::<Request>(line) {
                        Ok(req) => {
                            if s.handle_builtin(id, &req) {
                                continue;
                            }
                            if tx
                                .send(wrap(ServerMsg::Request { client: id, req }))
                                .is_err()
                            {
                                break;
                            }
                        }
                        Err(e) => {
                            // Answer with the id if it can be recovered, else as id 0.
                            let rid = serde_json::from_str::<Value>(line)
                                .ok()
                                .and_then(|v| v.get("id").and_then(Value::as_u64))
                                .unwrap_or(0);
                            s.reply(
                                id,
                                Some(rid),
                                Err(RpcError::new(RpcError::PARSE, e.to_string())),
                            );
                        }
                    }
                }
                let slot = s.inner.clients.lock().unwrap().remove(&id);
                if let Some(slot) = slot {
                    slot.out.kill(); // the peer is gone: do not wait for queued output
                }
                let _ = tx.send(wrap(ServerMsg::Disconnected(id)));
            });
    }

    /// `subscribe` / `unsubscribe` / `ping` are answered here, not by the daemon.
    fn handle_builtin(&self, client: ClientId, req: &Request) -> bool {
        match req.method.as_str() {
            "subscribe" | "unsubscribe" => {
                let topics: Vec<String> = req
                    .params
                    .get("topics")
                    .and_then(|t| serde_json::from_value(t.clone()).ok())
                    .unwrap_or_default();
                let mut clients = self.inner.clients.lock().unwrap();
                if let Some(slot) = clients.get_mut(&client) {
                    if req.method == "subscribe" {
                        slot.topics.extend(topics);
                    } else {
                        slot.topics.retain(|t| !topics.contains(t));
                    }
                    let now = slot.topics.clone();
                    drop(clients);
                    self.reply(client, req.id, Ok(json!({ "topics": now })));
                }
                true
            }
            "ping" => {
                self.reply(client, req.id, Ok(json!("pong")));
                true
            }
            _ => false,
        }
    }

    fn write(&self, client: ClientId, msg: &Outgoing) {
        let mut line = match serde_json::to_string(msg) {
            Ok(l) => l,
            Err(e) => {
                log::error!("ipc: serialize: {e}");
                return;
            }
        };
        line.push('\n');
        // Never blocks: the line is queued for the client's writer thread. A client that is
        // too slow is shut down; its reader thread then removes it.
        let clients = self.inner.clients.lock().unwrap();
        if let Some(slot) = clients.get(&client) {
            if !slot.out.send(line.into_bytes()) {
                log::warn!("ipc: dropping unresponsive client {client}");
            }
        }
    }

    /// Answers a request; no-op for notifications (`id == None`).
    pub fn reply(&self, client: ClientId, id: Option<u64>, result: RpcResult) {
        let Some(id) = id else { return };
        let msg = match result {
            Ok(v) => Outgoing::Response {
                id,
                result: Some(v),
                error: None,
            },
            Err(e) => Outgoing::Response {
                id,
                result: None,
                error: Some(e),
            },
        };
        self.write(client, &msg);
    }

    /// Register an implicit subscription (for example, volume updates for a new player).
    /// A client with an explicit subscription still receives each event just once.
    pub fn subscribe(&self, client: ClientId, topic: &str) {
        if let Some(slot) = self.inner.clients.lock().unwrap().get_mut(&client) {
            slot.topics.insert(topic.to_owned());
        }
    }

    /// Sends an event to every client subscribed to a matching prefix.
    pub fn emit(&self, event: &str, data: Value) {
        self.emit_with(event, || data);
    }

    /// Avoid building large payloads (e.g. live frames) without a subscriber.
    pub fn emit_with(&self, event: &str, build: impl FnOnce() -> Value) {
        let targets: Vec<ClientId> = {
            let clients = self.inner.clients.lock().unwrap();
            clients
                .iter()
                .filter(|(_, s)| {
                    s.topics
                        .iter()
                        .any(|t| t == "*" || event.starts_with(t.as_str()))
                })
                .map(|(id, _)| *id)
                .collect()
        };
        if targets.is_empty() {
            return;
        }
        let msg = Outgoing::Event(Event {
            event: event.to_string(),
            data: build(),
        });
        for c in targets {
            self.write(c, &msg);
        }
    }

    /// Sends an event to one client regardless of its subscriptions (e.g. a command for a
    /// registered player).
    pub fn send_to(&self, client: ClientId, event: &str, data: Value) {
        self.write(
            client,
            &Outgoing::Event(Event {
                event: event.to_string(),
                data,
            }),
        );
    }

    pub fn is_connected(&self, client: ClientId) -> bool {
        self.inner.clients.lock().unwrap().contains_key(&client)
    }

    pub fn path(&self) -> &Path {
        &self.inner.path
    }
}
