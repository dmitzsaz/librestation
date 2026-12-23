//! One socket and one refresh writer. No network or disk waits on the voice loop.
use super::{
    profile::Device,
    station::{Call, Catalog, SessionEnded, MAX_FRAME},
    Event,
};
use crate::thinker::DeviceCall;
use serde_json::json;
use std::collections::{HashSet, VecDeque};
use std::io::ErrorKind;
use std::net::{SocketAddr, TcpStream};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc, OnceLock, Weak};
use std::time::{Duration, Instant};
use tungstenite::{client::IntoClientRequest, protocol::WebSocketConfig, Message, WebSocket};

type Socket = WebSocket<TcpStream>;
const TOOLS_HEADER: &str = "X-Station-Tools";
const PROBE_AFTER: Duration = Duration::from_secs(5);

pub(super) enum Update {
    Online(Weak<Catalog>),
    Call(Call),
    Offline(String),
    Event(Event),
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Destination {
    Agent,
    Codex,
}

#[derive(Clone)]
pub(super) struct Outbound {
    // Whichever side claims the request first owns it across reconnects.
    // Once a socket write starts, even an error can mean it was delivered.
    destination: Arc<OnceLock<Destination>>,
    pub json: String,
    pub cancelled: Arc<AtomicBool>,
    pub deadline: Instant,
}

impl Outbound {
    pub fn new(json: String, cancelled: Arc<AtomicBool>) -> Self {
        Self {
            destination: Arc::default(),
            json,
            cancelled,
            deadline: Instant::now() + Duration::from_secs(60),
        }
    }

    pub fn claim_remote(&self) -> bool {
        *self.destination.get_or_init(|| Destination::Agent) == Destination::Agent
    }

    pub fn claim_local(&self) -> bool {
        self.destination.set(Destination::Codex).is_ok()
    }

    pub fn live(&self) -> bool {
        !self.cancelled.load(Ordering::Acquire) && Instant::now() < self.deadline
    }
}

pub(super) enum Command {
    // The conversation owns the frame until acceptance, timeout or cancellation.
    Send(Weak<Outbound>),
    Handled(u64),
    SessionEnded(SessionEnded),
    ToolResult {
        deadline: Instant,
        catalog: Weak<Catalog>,
        frame: Weak<Outbound>,
        json: String,
    },
}

fn connect(addr: SocketAddr, access: &str) -> Result<(Socket, bool), String> {
    let timeout = Duration::from_secs(8);
    let tcp = TcpStream::connect_timeout(&addr, timeout).map_err(|e| e.to_string())?;
    tcp.set_nodelay(true).map_err(|e| e.to_string())?;
    tcp.set_read_timeout(Some(timeout))
        .map_err(|e| e.to_string())?;
    tcp.set_write_timeout(Some(timeout))
        .map_err(|e| e.to_string())?;
    let mut req = format!("ws://{addr}/v1/ws")
        .into_client_request()
        .map_err(|_| "invalid address")?;
    req.headers_mut().insert(
        "Authorization",
        format!("Bearer {access}")
            .parse()
            .map_err(|_| "invalid token")?,
    );
    req.headers_mut().insert(TOOLS_HEADER, "1".parse().unwrap());
    let config = WebSocketConfig::default()
        .max_message_size(Some(256 << 10))
        .max_frame_size(Some(256 << 10));
    let (ws, response) = tungstenite::client::client_with_config(req, tcp, Some(config))
        .map_err(|_| "Agent WebSocket handshake failed")?;
    ws.get_ref()
        .set_read_timeout(Some(Duration::from_millis(100)))
        .map_err(|e| e.to_string())?;
    let negotiated = response
        .headers()
        .get(TOOLS_HEADER)
        .is_some_and(|v| v == "1");
    Ok((ws, negotiated))
}

fn send(ws: &mut Socket, text: String) -> Result<(), String> {
    ws.send(Message::text(text))
        .map_err(|_| "Agent socket write failed".into())
}

fn ack(ws: &mut Socket, id: u64) -> Result<(), String> {
    send(ws, json!({"type":"ack", "event_id":id}).to_string())
}

pub(super) struct Worker {
    pub device: Device,
    pub station_device: DeviceCall,
    pub path: PathBuf,
    pub commands: mpsc::Receiver<Command>,
    pub updates: mpsc::SyncSender<Update>,
    pub processed: VecDeque<u64>,
    pub delivering: HashSet<u64>,
}

impl Worker {
    pub fn run(mut self) {
        let mut delay = 1;
        loop {
            let start = Instant::now();
            let result = self
                .device
                .refresh(&self.path)
                .and_then(|token| connect(self.device.addr, &token))
                .and_then(|ws| self.session(ws, PROBE_AFTER));
            let Err(reason) = result else { return };
            if self.updates.send(Update::Offline(reason.clone())).is_err() {
                return;
            }
            if start.elapsed() >= Duration::from_secs(60) {
                delay = 1;
            }
            log::warn!("Agent: {reason}, reconnecting in {delay}s");
            let retry = Instant::now() + Duration::from_secs(delay);
            // Finish deliveries even while offline. The voice loop resubmits
            // unaccepted requests when it receives Online on the next socket.
            loop {
                match self
                    .commands
                    .recv_timeout(retry.saturating_duration_since(Instant::now()))
                {
                    Ok(Command::Handled(id)) => {
                        if let Err(e) = self.remember(id) {
                            log::warn!("Agent: {e}");
                        }
                    }
                    Ok(
                        Command::Send(_) | Command::ToolResult { .. } | Command::SessionEnded(_),
                    ) => {}
                    Err(mpsc::RecvTimeoutError::Disconnected) => return,
                    Err(mpsc::RecvTimeoutError::Timeout) => break,
                }
            }
            delay = (delay * 2).min(60);
        }
    }

    fn remember(&mut self, id: u64) -> Result<(), String> {
        self.delivering.remove(&id);
        self.device.remember(&self.path, id)?;
        self.processed.push_back(id);
        if self.processed.len() > 1024 {
            self.processed.pop_front();
        }
        Ok(())
    }

    fn flush_commands(&mut self, ws: &mut Socket, current: &Weak<Catalog>) -> Result<bool, String> {
        loop {
            match self.commands.try_recv() {
                Ok(Command::Send(frame)) => {
                    if let Some(frame) = frame.upgrade() {
                        if frame.live() && frame.claim_remote() {
                            send(ws, frame.json.clone())?;
                        }
                    }
                }
                Ok(Command::SessionEnded(receipt)) => {
                    // The station has already closed the session and dropped
                    // its Outbound. Only the original connection may get the receipt.
                    if Instant::now() < receipt.deadline
                        && current.ptr_eq(&receipt.catalog)
                        && current.strong_count() > 0
                    {
                        send(ws, receipt.json)?;
                    }
                }
                Ok(Command::ToolResult {
                    deadline,
                    catalog,
                    frame,
                    json,
                }) => {
                    if Instant::now() < deadline
                        && current.ptr_eq(&catalog)
                        && current.strong_count() > 0
                        && frame.upgrade().is_some_and(|f| f.live())
                    {
                        send(ws, json)?;
                    }
                }
                Ok(Command::Handled(id)) => {
                    if !self.delivering.contains(&id) {
                        continue;
                    }
                    self.remember(id)?;
                    ack(ws, id)?;
                }
                Err(mpsc::TryRecvError::Disconnected) => return Ok(false),
                Err(mpsc::TryRecvError::Empty) => return Ok(true),
            }
        }
    }

    fn session(
        &mut self,
        (mut ws, negotiated): (Socket, bool),
        probe_after: Duration,
    ) -> Result<(), String> {
        // This is the only long-lived strong reference. A disconnect also
        // invalidates calls already in the voice loop or waiting for IPC.
        let catalog = negotiated.then(|| {
            Arc::new(Catalog::new(
                self.station_device.clone(),
                crate::hass::configured(),
            ))
        });
        let current = catalog.as_ref().map(Arc::downgrade).unwrap_or_default();
        let start = Instant::now();
        let mut ready = !negotiated;
        if let Some(tools) = &catalog {
            send(&mut ws, tools.offer()?)?;
        } else if self.updates.send(Update::Online(Weak::new())).is_err() {
            return Ok(());
        }
        let mut last_frame = start;
        let mut ping_sent = false;
        loop {
            if !ready && start.elapsed() >= Duration::from_secs(8) {
                return Err("Agent station tools handshake timed out".into());
            }
            // Detect a silent network loss without delaying every delegation
            // by a round trip or waiting a full minute for a TCP error.
            let idle = last_frame.elapsed();
            if idle >= probe_after * 2 {
                return Err("Agent heartbeat timed out".into());
            }
            if ready && !ping_sent && idle >= probe_after {
                ws.send(Message::Ping(Default::default()))
                    .map_err(|_| "Agent ping failed")?;
                ping_sent = true;
            }
            // While the probe is unanswered keep new requests unclaimed.
            if ready && !ping_sent && !self.flush_commands(&mut ws, &current)? {
                return Ok(());
            }
            match ws.read() {
                Ok(Message::Text(t)) => {
                    let event: Event =
                        serde_json::from_str(&t).map_err(|_| "invalid agent event")?;
                    if event.kind == "tools_ready" {
                        if ready
                            || t.len() > MAX_FRAME
                            || event.event_id.is_some()
                            || event.count != catalog.as_ref().map(|c| c.len())
                        {
                            return Err("Invalid agent station tools confirmation".into());
                        }
                        ready = true;
                        if self.updates.send(Update::Online(current.clone())).is_err() {
                            return Ok(());
                        }
                    } else if event.kind == "tool_call" {
                        if !ready || !negotiated || t.len() > MAX_FRAME || event.event_id.is_some()
                        {
                            return Err("Invalid agent station tool frame".into());
                        }
                        let call =
                            serde_json::from_str(&t).map_err(|_| "Invalid agent station call")?;
                        if self.updates.send(Update::Call(call)).is_err() {
                            return Ok(());
                        }
                    } else {
                        if let Some(id) = event.event_id {
                            if self.processed.contains(&id) {
                                ack(&mut ws, id)?;
                                continue;
                            }
                            if !self.delivering.insert(id) {
                                continue;
                            }
                        }
                        if self.updates.send(Update::Event(event)).is_err() {
                            return Ok(());
                        }
                    }
                }
                Ok(Message::Ping(_)) => ws.flush().map_err(|_| "Agent pong failed")?,
                Ok(Message::Close(_)) => return Err("Agent closed the connection".into()),
                Ok(_) => {}
                Err(tungstenite::Error::Io(e))
                    if matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) =>
                {
                    continue
                }
                Err(_) => return Err("Agent socket read failed".into()),
            }
            last_frame = Instant::now();
            ping_sent = false;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::super::{profile::Profile, Client};
    use super::*;
    use crate::thinker::{
        external::{Action, Backend},
        Answer,
    };
    use std::net::TcpListener;
    use tungstenite::handshake::server::{Request, Response};

    #[test]
    fn unanswered_probe_hands_an_unsent_request_to_codex() {
        let (commands, rx) = mpsc::channel();
        let (tx, updates) = mpsc::sync_channel(64);
        let device = Device {
            device_id: 7,
            addr: "100.65.0.1:8092".parse().unwrap(),
            name: "hall".into(),
        };
        let mut client = Client::new(commands, updates);
        let mut worker = Worker {
            device,
            path: PathBuf::new(),
            commands: rx,
            updates: tx,
            processed: Default::default(),
            delivering: Default::default(),
            station_device: Arc::new(|_, _, _| unreachable!()),
        };
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let pump = std::thread::spawn(move || {
            let error = worker
                .session(
                    connect(addr, "fixture").unwrap(),
                    Duration::from_millis(300),
                )
                .unwrap_err();
            assert!(error.contains("heartbeat"));
            worker.updates.send(Update::Offline(error)).unwrap();
        });
        let (tcp, _) = listener.accept().unwrap();
        tcp.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
        let mut ws = tungstenite::accept(tcp).unwrap();
        // Tungstenite queues the automatic pong until the next read/write.
        assert!(matches!(ws.read().unwrap(), Message::Ping(_)));
        assert!(client.poll(Instant::now()).is_empty());
        assert!(client.online);
        assert!(client
            .dispatch(1, Some("d".into()), "Прогноз погоды", Default::default())
            .is_none());
        pump.join().unwrap();
        let replies = client.poll(Instant::now());
        assert_eq!(replies.len(), 1);
        assert!(matches!(
            &replies[0].action,
            Action::Local { text, context } if text == "Прогноз погоды" && !context.is_empty()
        ));
        assert!(!client.online);
        assert!(client.pending.is_none());
    }

    #[test]
    fn station_actions_and_terminal_receipt_on_a_live_socket() {
        use serde_json::Value;

        let (commands, rx) = mpsc::channel();
        let (tx, updates) = mpsc::sync_channel(64);
        let device = Device {
            device_id: 7,
            addr: "100.65.0.1:8092".parse().unwrap(),
            name: "hall".into(),
        };
        let mut client = Client::new(commands, updates);
        let (used, calls) = mpsc::channel();
        let mut worker = Worker {
            device,
            path: PathBuf::new(),
            commands: rx,
            updates: tx,
            processed: Default::default(),
            delivering: Default::default(),
            station_device: Arc::new(move |svc, method, args| {
                used.send((svc.to_owned(), method.to_owned(), args))
                    .unwrap();
                Ok(json!({"ok":true,"art_url":"private"}))
            }),
        };
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let pump = std::thread::spawn(move || {
            worker.session(connect(addr, "fixture").unwrap(), PROBE_AFTER)
        });
        let peer = std::thread::spawn(move || {
            let (tcp, _) = listener.accept().unwrap();
            tcp.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
            #[allow(clippy::result_large_err)]
            let mut ws = tungstenite::accept_hdr(tcp, |req: &Request, mut res: Response| {
                assert_eq!(req.headers()[TOOLS_HEADER], "1");
                res.headers_mut().insert(TOOLS_HEADER, "1".parse().unwrap());
                Ok(res)
            })
            .unwrap();
            let read = |ws: &mut Socket| -> Value {
                serde_json::from_str(ws.read().unwrap().to_text().unwrap()).unwrap()
            };
            let write = |ws: &mut Socket, v: Value| send(ws, v.to_string()).unwrap();
            let catalog = read(&mut ws);
            assert_eq!(catalog["type"], "tools");
            let tools = catalog["tools"].as_array().unwrap();
            assert!(tools.iter().any(|t| t["name"] == "music_play"));
            write(&mut ws, json!({"type":"tools_ready","count":tools.len()}));
            let request = read(&mut ws);
            assert_eq!(request["station_tools"], true);
            assert_eq!(
                request["text"],
                "Включи Song, приглуши подсветку и напомни через час отдохнуть"
            );
            let rid = &request["request_id"];
            write(&mut ws, json!({"type":"accepted","request_id":rid}));
            for (id, name, args) in [
                ("a", "music_play", json!({"query":"Song","kind":"track"})),
                ("b", "ambient_set", json!({"brightness":0.2})),
            ] {
                let call = json!({"type":"tool_call","request_id":rid,"call_id":id,"name":name,"arguments":args});
                write(&mut ws, call.clone());
                assert_eq!(
                    read(&mut ws),
                    json!({"type":"tool_result","call_id":id,"request_id":rid,"result":{"ok":true}})
                );
                write(&mut ws, call);
            }
            write(
                &mut ws,
                json!({"type":"answer","request_id":rid,"text":"Готово"}),
            );
            assert!(tools.iter().any(|t| t["name"] == "end_session"));
            let second = read(&mut ws);
            let rid = &second["request_id"];
            write(&mut ws, json!({"type":"accepted","request_id":rid}));
            write(
                &mut ws,
                json!({"type":"tool_call","request_id":rid,"call_id":"c","name":"end_session","arguments":{}}),
            );
            assert_eq!(
                read(&mut ws),
                json!({"type":"tool_result","call_id":"c","request_id":rid,"result":{"ended":true}})
            );
            ws.send(Message::Ping(vec![5].into())).unwrap();
            assert_eq!(ws.read().unwrap(), Message::Pong(vec![5].into()));
        });
        let old = Arc::new(Catalog::new(Arc::new(|_, _, _| unreachable!()), false));
        let until = Instant::now() + Duration::from_secs(6);
        let mut submitted = false;
        let cancelled = Arc::new(AtomicBool::new(false));
        loop {
            let replies = client.poll(Instant::now());
            if client.online && !submitted {
                assert!(client.tool_count() > 0);
                client
                    .submit(
                        1,
                        Some("d".into()),
                        "Включи Song, приглуши подсветку и напомни через час отдохнуть",
                        Default::default(),
                    )
                    .unwrap();
                // Even with a live outbound, results for an older socket must vanish.
                client
                    .commands
                    .send(Command::ToolResult {
                        deadline: until,
                        catalog: Arc::downgrade(&old),
                        frame: Arc::downgrade(&client.pending.as_ref().unwrap().frame),
                        json: "stale".into(),
                    })
                    .unwrap();
                submitted = true;
            }
            if let Some(reply) = replies.first() {
                if matches!(reply.action, Action::Done(Answer::EndSession)) {
                    cancelled.store(true, Ordering::Release);
                    assert!(client.pending.is_none());
                    break;
                }
                assert!(matches!(&reply.action, Action::Done(Answer::Speak(t)) if t == "Готово"));
                client
                    .commands
                    .send(Command::SessionEnded(SessionEnded {
                        deadline: until,
                        catalog: Arc::downgrade(&old),
                        json: "stale".into(),
                    }))
                    .unwrap();
                client
                    .submit(1, Some("d2".into()), "test", cancelled.clone())
                    .unwrap();
            }
            assert!(Instant::now() < until);
            std::thread::sleep(Duration::from_millis(2));
        }
        peer.join().unwrap();
        let _ = pump.join().unwrap();
        assert_eq!(client.tool_count(), 0);
        assert_eq!(
            calls.try_recv().unwrap(),
            (
                "mediad".into(),
                "music.play".into(),
                json!({"query":"Song","kind":"track"})
            )
        );
        assert_eq!(
            calls.try_recv().unwrap(),
            (
                "ambilightd".into(),
                "ambient.set".into(),
                json!({"brightness":0.2})
            )
        );
        assert!(calls.try_recv().is_err());
    }

    #[test]
    fn heartbeat_and_replay_while_announcement_is_queued() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("agent.json");
        std::fs::write(&path,br#"{"enabled":true,"addr":"100.65.0.1:8092","name":"hall","device_id":7,"refresh_token":"fixture","processed":[8]}"#).unwrap();
        let profile = Profile::load(&path).unwrap().unwrap();
        let (tx, commands) = mpsc::channel();
        let (updates, rx) = mpsc::sync_channel(64);
        let mut worker = Worker {
            device: profile.device,
            station_device: Arc::new(|_, _, _| panic!("unexpected IPC")),
            path: path.clone(),
            commands,
            updates,
            processed: profile.processed,
            delivering: HashSet::new(),
        };
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let client = std::thread::spawn(move || {
            worker.session(connect(addr, "fixture").unwrap(), PROBE_AFTER)
        });
        let (tcp, _) = listener.accept().unwrap();
        let timeout = Duration::from_secs(3);
        tcp.set_read_timeout(Some(timeout)).unwrap();
        // The server callback's error type is tungstenite's HTTP response.
        #[allow(clippy::result_large_err)]
        let mut ws = tungstenite::accept_hdr(tcp, |req: &Request, res: Response| {
            assert_eq!(req.uri().path(), "/v1/ws");
            assert_eq!(req.headers()["authorization"], "Bearer fixture");
            assert_eq!(req.headers()[TOOLS_HEADER], "1");
            assert!(req.headers().get("origin").is_none());
            Ok(res)
        })
        .unwrap();
        assert!(matches!(rx.recv_timeout(timeout), Ok(Update::Online(c)) if c.upgrade().is_none()));
        let event =
            |id| Message::text(json!({"type":"reminder","event_id":id,"text":"Пора"}).to_string());
        let receipt = |id| Message::text(json!({"type":"ack","event_id":id}).to_string());
        ws.send(event(8)).unwrap();
        assert_eq!(ws.read().unwrap(), receipt(8));
        ws.send(event(10)).unwrap();
        ws.send(event(10)).unwrap();
        ws.send(Message::Ping(vec![5].into())).unwrap();
        assert!(matches!(
            rx.recv_timeout(timeout),
            Ok(Update::Event(Event {
                event_id: Some(10),
                ..
            }))
        ));
        assert_eq!(ws.read().unwrap(), Message::Pong(vec![5].into()));
        assert!(rx.try_recv().is_err());
        assert!(!Profile::load(&path)
            .unwrap()
            .unwrap()
            .processed
            .contains(&10));
        tx.send(Command::Handled(10)).unwrap();
        assert_eq!(ws.read().unwrap(), receipt(10));
        assert!(Profile::load(&path)
            .unwrap()
            .unwrap()
            .processed
            .contains(&10));
        ws.send(event(10)).unwrap();
        assert_eq!(ws.read().unwrap(), receipt(10));
        assert!(rx.try_recv().is_err());
        drop(tx);
        client.join().unwrap().unwrap();
    }
}
