//! Auvren catalog and playback. Only worker threads touch HTTP and ALSA.
mod audio;
mod catalog;

use ls_hal::{HwMode, OutputPolicy};
use ls_ipc::{services, socket_path, Link, LinkEvent};
use ls_media::{artwork, PlayState};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::net::{IpAddr, Ipv4Addr};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Sender, SyncSender};
use std::thread;
use std::time::{Duration, Instant};

enum Msg {
    Media(LinkEvent),
    Auvren(Event),
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Config {
    #[serde(default)]
    mode: HwMode,
    #[serde(default)]
    outputs: OutputPolicy,
    pub url: String,
    pub pcm: Option<String>,
    /// Local address reachable by clients of metadata.art_url. Loopback by default.
    pub artwork_ip: Option<IpAddr>,
}

#[derive(Clone)]
pub struct File {
    url: String,
    size: u64,
}

pub enum Answer {
    Data(Value),
    Play(Queue, Value),
}

pub enum Event {
    Resolved(u64, Result<Answer, Value>),
    Artwork(u64, artwork::Artwork),
    Progress(u64, PlayState, u64),
    Failed(u64, Value),
}

struct Job {
    id: u64,
    method: String,
    params: Value,
    deadline: Instant,
}

pub struct Queue {
    context: Value,
    tracks: Vec<(File, Value)>,
    index: usize,
}

impl Queue {
    fn status(&self) -> Value {
        json!({"index":self.index,"length":self.tracks.len(),"shuffle":false,"repeat":"off"})
    }

    fn window(&self, params: &Value) -> Value {
        let n = |k, default| params[k].as_u64().unwrap_or(default).min(100) as usize;
        let start = self.index.saturating_sub(n("before", 2));
        let end = (self.index + 1 + n("after", 5)).min(self.tracks.len());
        let mut status = self.status();
        status["context"] = self.context.clone();
        status["items"] = self.tracks[start..end]
            .iter()
            .map(|(_, item)| item.clone())
            .collect();
        status
    }
}

struct Session {
    // Every track gets its own id, even within the same album. Delayed audio
    // and artwork events must never be applied to a newer track.
    id: u64,
    queue: Queue,
    controls: Sender<String>,
    artwork: Option<artwork::Artwork>,
}

pub struct Provider {
    catalog: SyncSender<Job>,
    media: Link,
    pending: BTreeMap<u64, (u64, Instant)>,
    snapshot: Value,
    generation: Option<u64>,
    player: Sender<audio::Start>,
    shared_output: bool,
    writer: thread::JoinHandle<()>,
    active: Option<Session>,
    next_id: u64,
}

fn error(reason: &str, message: impl Into<String>) -> Value {
    json!({"reason": reason, "message":message.into()})
}

impl Provider {
    fn spawn(cfg: Config, tx: Sender<Msg>) -> Result<Self, String> {
        let base = cfg.url.trim_end_matches('/').to_owned();
        let uri = base.parse::<ureq::http::Uri>().map_err(|e| e.to_string())?;
        if uri.scheme_str() != Some("http")
            || uri.host().is_none()
            || uri.query().is_some()
            || uri.authority().is_some_and(|s| s.as_str().contains('@'))
        {
            return Err("url must be an HTTP server address".into());
        }
        let timeout = Some(Duration::from_secs(5));
        let http: ureq::Agent = ureq::Agent::config_builder()
            .proxy(None)
            .max_redirects(0)
            .http_status_as_error(false)
            .timeout_resolve(timeout)
            .timeout_connect(timeout)
            .timeout_recv_response(timeout)
            .timeout_per_read(timeout)
            .timeout_per_write(timeout)
            .build()
            .into();
        let pcm = (cfg.mode == HwMode::Device && cfg.outputs.audio)
            .then(|| cfg.pcm.unwrap_or_else(|| "default".into()));
        let shared_output = matches!(pcm.as_deref(), Some("default" | "speakers"))
            && std::env::args().any(|a| a == "--shared-output");
        let ip = cfg.artwork_ip.unwrap_or(Ipv4Addr::LOCALHOST.into());
        if ip.is_unspecified() || ip.is_multicast() {
            return Err("artwork_ip must name one local address".into());
        }
        let media = Link::spawn(
            "mediad",
            socket_path(services::MEDIAD),
            vec![],
            tx.clone(),
            Msg::Media,
        );
        let (player, writer) = audio::spawn(http.clone(), pcm, ip, tx.clone());
        let (catalog, jobs) = mpsc::sync_channel::<Job>(16);
        thread::spawn(move || {
            let mut index = catalog::Catalog::default();
            for job in jobs {
                let left = job.deadline.saturating_duration_since(Instant::now());
                let mut result = if left.is_zero() {
                    Err(error("timeout", "Auvren request expired"))
                } else {
                    index
                        .refresh(&http, &base, left)
                        .and_then(|_| index.answer(&job.method, &job.params))
                };
                if Instant::now() >= job.deadline {
                    result = Err(error("timeout", "Auvren request expired"));
                }
                if tx
                    .send(Msg::Auvren(Event::Resolved(job.id, result)))
                    .is_err()
                {
                    break;
                }
            }
        });
        Ok(Self {
            catalog,
            media,
            pending: BTreeMap::new(),
            snapshot: Value::Null,
            generation: None,
            player,
            shared_output,
            writer,
            active: None,
            next_id: 0,
        })
    }

    pub fn shutdown(self) {
        drop(self.active);
        drop(self.player);
        let _ = self.writer.join();
    }
}

impl Provider {
    fn send(&self, method: &str, data: Value) {
        let Some(generation) = self.generation else {
            return;
        };
        if let Err(e) = self.media.call_on(generation, method, data) {
            log::warn!("{method}: {e}");
            self.media.reset(generation);
        }
    }

    fn connected(&mut self) {
        self.generation = self.media.generation();
        self.send("player.register",json!({
            "player":"auvren","caps":["play","pause","stop","next","previous"],
            "handoff":"pause","transient":true,"shared_output":self.shared_output,
            "provider":{"name":"auvren","kinds":["track","album"],"features":["search","get","list","play","queue"]}
        }));
        if !self.snapshot.is_null() {
            self.send("player.update", self.snapshot.clone());
        }
    }

    fn update(&mut self, data: Value) {
        for (k, v) in data.as_object().unwrap() {
            self.snapshot[k] = v.clone();
        }
        self.send("player.update", data);
    }

    fn reply(&self, rid: u64, reply: Result<Value, Value>) {
        self.send(
            "provider.reply",
            match reply {
                Ok(result) => json!({"rid":rid,"result":result}),
                Err(error) => json!({"rid":rid,"error":error}),
            },
        );
    }

    pub fn request(&mut self, event: &str, data: Value) {
        let Some(rid) = data["rid"].as_u64() else {
            return;
        };
        if event == "provider.cancel" {
            let before = self.pending.len();
            self.pending.retain(|_, (request, _)| *request != rid);
            let cancelled = before != self.pending.len();
            if let Some(reply) = data["reply"].as_u64() {
                self.reply(reply, Ok(json!({"cancelled":cancelled})));
                if cancelled {
                    self.reply(rid, Err(error("cancelled", "cancelled")));
                }
            }
            return;
        }
        let Some(method) = data["method"].as_str() else {
            self.reply(rid, Err(error("bad_params", "missing method")));
            return;
        };
        if method == "queue" {
            let result = self
                .active
                .as_ref()
                .map(|s| s.queue.window(&data["params"]))
                .ok_or_else(|| error("nothing_playing", "no active Auvren queue"));
            self.reply(rid, result);
            return;
        }
        if !matches!(method, "search" | "play" | "get" | "list") {
            self.reply(
                rid,
                Err(error("not_supported", format!("Auvren cannot {method}"))),
            );
            return;
        }
        self.next_id += 1;
        let Some(deadline) = data["deadline_ms"]
            .as_u64()
            .and_then(|ms| Instant::now().checked_add(Duration::from_millis(ms)))
        else {
            self.reply(rid, Err(error("bad_params", "invalid deadline")));
            return;
        };
        let job = Job {
            id: self.next_id,
            method: method.into(),
            params: data["params"].clone(),
            deadline,
        };
        if self.catalog.try_send(job).is_err() {
            self.reply(rid, Err(error("busy", "Auvren catalog busy")));
        } else {
            self.pending.insert(self.next_id, (rid, deadline));
        }
    }

    pub fn command(&mut self, cmd: String) {
        if cmd == "stop" {
            self.active = None;
            self.stopped();
        } else if cmd == "next" || cmd == "previous" {
            self.step(cmd == "next");
        } else if let Some(s) = &self.active {
            let _ = s.controls.send(cmd);
        }
    }

    fn begin(&mut self, queue: Queue) -> Result<(), Value> {
        let (controls, rx) = mpsc::channel();
        let (file, item) = &queue.tracks[queue.index];
        let update = json!({"player":"auvren","state":"buffering",
            "position_ms":0,"source":"local","app":"Auvren","context":queue.context,
            "item":item,"queue":queue.status(),
            "metadata":{"title":item["title"],"artist":item["artists"][0]["name"],
                "album":item["album"]["title"],"duration_ms":item["duration_ms"]}});
        self.next_id += 1;
        self.player
            .send(audio::Start {
                rid: self.next_id,
                file: file.clone(),
                controls: rx,
            })
            .map_err(|_| error("provider_unavailable", "Auvren player stopped"))?;
        self.active = Some(Session {
            id: self.next_id,
            queue,
            controls,
            artwork: None,
        });
        self.update(update);
        Ok(())
    }

    fn step(&mut self, forward: bool) {
        let Some(session) = self.active.take() else {
            return;
        };
        let mut queue = session.queue;
        queue.index = if forward {
            queue.index + 1
        } else {
            queue.index.saturating_sub(1)
        };
        if queue.index >= queue.tracks.len() || self.begin(queue).is_err() {
            self.stopped();
        }
    }

    fn stopped(&mut self) {
        self.update(json!({"player":"auvren",
            "state":"stopped","position_ms":0,"metadata":{},"source":null,"app":null,
            "context":null,"item":null,"queue":null}));
    }

    pub fn event(&mut self, event: Event) {
        match event {
            Event::Resolved(job_id, answer) => {
                // Local job ids survive a coordinator restart, its wire ids do not.
                let Some((rid, deadline)) = self.pending.remove(&job_id) else {
                    return;
                };
                if self.generation.is_none() || self.media.generation() != self.generation {
                    return;
                }
                if Instant::now() >= deadline {
                    self.reply(rid, Err(error("timeout", "Auvren request expired")));
                    return;
                }
                match answer {
                    Err(e) => self.reply(rid, Err(e)),
                    Ok(Answer::Data(mut data)) => {
                        if let Some(art) = self
                            .active
                            .as_ref()
                            .filter(|s| {
                                s.queue.tracks[s.queue.index].1["ref"] == data["ref"]
                                    || s.queue.context["ref"] == data["ref"]
                            })
                            .and_then(|s| s.artwork.as_ref())
                        {
                            data["image"] = json!(art.url);
                        }
                        self.reply(rid, Ok(data));
                    }
                    Ok(Answer::Play(queue, data)) => {
                        let result = self.begin(queue).map(|_| data);
                        self.reply(rid, result);
                    }
                }
            }
            Event::Artwork(rid, art) => {
                let Some(session) = self.active.as_mut().filter(|s| s.id == rid) else {
                    return;
                };
                let mut data = self.snapshot.clone();
                data["item"]["image"] = json!(art.url);
                data["context"]["image"] = json!(art.url);
                data["metadata"]["art_url"] = json!(art.url);
                session.artwork = Some(art);
                self.update(data);
            }
            Event::Progress(rid, state, position_ms) => {
                if self.active.as_ref().is_none_or(|s| s.id != rid) {
                    return;
                }
                if state == PlayState::Stopped {
                    self.step(true);
                } else {
                    self.update(json!({
                        "player":"auvren","state":state,"position_ms":position_ms}));
                }
            }
            Event::Failed(rid, mut e) => {
                if self.active.as_ref().is_none_or(|s| s.id != rid) {
                    return;
                }
                let queue = self.active.take().unwrap().queue;
                e["ref"] = queue.tracks[queue.index].1["ref"].clone();
                log::warn!("Auvren: {}", e["message"]);
                self.send("provider.error", e);
                self.stopped();
            }
        }
    }
}

static STOP: AtomicBool = AtomicBool::new(false);
extern "C" fn stop(_: libc::c_int) {
    STOP.store(true, Ordering::Relaxed);
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    ls_ipc::init_logging("auvren-adapter");
    let path = std::env::args()
        .skip_while(|a| a != "--config")
        .nth(1)
        .ok_or("missing --config")?;
    let cfg: Config = serde_json::from_slice(&std::fs::read(path)?)?;
    let _lock = ls_ipc::instance_lock(&socket_path("auvren"))?;
    unsafe {
        libc::signal(libc::SIGTERM, stop as *const () as libc::sighandler_t);
        libc::signal(libc::SIGINT, stop as *const () as libc::sighandler_t);
    }
    let (tx, rx) = mpsc::channel();
    let mut player = Provider::spawn(cfg, tx)?;
    while !STOP.load(Ordering::Relaxed) {
        match rx.recv_timeout(Duration::from_millis(200)) {
            Ok(Msg::Media(LinkEvent::Connected)) => player.connected(),
            Ok(Msg::Media(LinkEvent::Disconnected)) => {
                player.generation = None;
                player.pending.clear();
            }
            Ok(Msg::Media(LinkEvent::Event(e))) => match e.event.as_str() {
                "provider.request" | "provider.cancel" => player.request(&e.event, e.data),
                "player.command" => {
                    if let Some(cmd) = e.data["cmd"].as_str() {
                        player.command(cmd.to_owned());
                    }
                }
                _ => {}
            },
            Ok(Msg::Auvren(e)) => player.event(e),
            Err(mpsc::RecvTimeoutError::Disconnected) => break,
            Err(mpsc::RecvTimeoutError::Timeout) => {}
        }
    }
    player.shutdown();
    Ok(())
}
