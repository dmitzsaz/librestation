//! In-process provider. The daemon owns request cancellation and decides when
//! a resolved play may take effect. Only worker threads touch HTTP and ALSA.

mod audio;
mod catalog;

use super::{Daemon, Msg, PlayState};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::BTreeSet;
use std::sync::mpsc::{self, Sender, SyncSender};
use std::thread;
use std::time::{Duration, Instant};

/// IPC clients are numbered from 1. Reserve a separate identity so the normal
/// provider ownership, playback waiters and focus rules apply to Auvren too.
pub const CLIENT: u64 = u64::MAX;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Config {
    pub url: String,
    pub pcm: Option<String>,
}

#[derive(Clone)]
pub struct File {
    url: String,
    size: u64,
}

pub enum Answer {
    Data(Value),
    Play(File, Value),
}

pub enum Event {
    Resolved(u64, Result<Answer, Value>),
    Progress(u64, PlayState, u64),
    Failed(u64, Value),
}

struct Job {
    rid: u64,
    method: String,
    params: Value,
    deadline: Instant,
}

struct Session {
    rid: u64,
    reference: Value,
    controls: Sender<String>,
}

pub struct Provider {
    catalog: SyncSender<Job>,
    pending: BTreeSet<u64>,
    player: Sender<audio::Start>,
    writer: thread::JoinHandle<()>,
    active: Option<Session>,
}

fn error(reason: &str, message: impl Into<String>) -> Value {
    json!({"reason": reason, "message":message.into()})
}

impl Provider {
    pub fn spawn(cfg: Config, audio_enabled: bool, tx: Sender<Msg>) -> Result<Self, String> {
        let base = cfg.url.trim_end_matches('/').to_owned();
        let uri = base.parse::<ureq::http::Uri>().map_err(|e| e.to_string())?;
        if uri.scheme_str() != Some("http")
            || uri.host().is_none()
            || uri.query().is_some()
            || uri.authority().is_some_and(|s| s.as_str().contains('@'))
        {
            return Err("music.auvren.url must be an HTTP server address".into());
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
        let pcm = audio_enabled.then(|| cfg.pcm.unwrap_or_else(|| "default".into()));
        let (player, writer) = audio::spawn(http.clone(), pcm, tx.clone());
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
                    .send(Msg::Auvren(Event::Resolved(job.rid, result)))
                    .is_err()
                {
                    break;
                }
            }
        });
        Ok(Self {
            catalog,
            pending: BTreeSet::new(),
            player,
            writer,
            active: None,
        })
    }

    pub fn shutdown(self) {
        drop(self.active);
        drop(self.player);
        let _ = self.writer.join();
    }
}

impl Daemon {
    pub fn register_auvren(&mut self) {
        self.handle_sync(
            CLIENT,
            "player.register",
            &json!({
                "player":"auvren","caps":["play","pause","stop"],
                "provider":{"name":"auvren","kinds":["track"],"features":["search","get","play"]}
            }),
        )
        .expect("valid internal player registration");
    }

    fn auvren_reply(&mut self, rid: u64, reply: Result<Value, Value>) {
        let (result, err) = match reply {
            Ok(v) => (Some(v), None),
            Err(e) => (None, Some(e)),
        };
        let out = self
            .music
            .reply(CLIENT, rid, result, err.as_ref(), Instant::now());
        self.run_music(out);
    }

    pub fn auvren_request(&mut self, event: &str, data: Value) {
        let Some(a) = self.auvren.as_mut() else {
            return;
        };
        let rid = data["rid"].as_u64().unwrap();
        if event == "provider.cancel" {
            let cancelled = a.pending.remove(&rid);
            if let Some(reply) = data["reply"].as_u64() {
                self.auvren_reply(reply, Ok(json!({"cancelled":cancelled})));
                if cancelled {
                    self.auvren_reply(rid, Err(error("cancelled", "cancelled")));
                }
            }
            return;
        }
        let method = data["method"].as_str().unwrap();
        if !matches!(method, "search" | "play" | "get") {
            self.auvren_reply(
                rid,
                Err(error("not_supported", format!("Auvren cannot {method}"))),
            );
            return;
        }
        let job = Job {
            rid,
            method: method.into(),
            params: data["params"].clone(),
            deadline: Instant::now() + Duration::from_millis(data["deadline_ms"].as_u64().unwrap()),
        };
        if a.catalog.try_send(job).is_err() {
            self.auvren_reply(rid, Err(error("busy", "Auvren catalog busy")));
        } else {
            a.pending.insert(rid);
        }
    }

    pub fn auvren_command(&mut self, cmd: String) {
        let Some(a) = self.auvren.as_mut() else {
            return;
        };
        if cmd == "stop" {
            a.active = None;
            self.auvren_stopped();
        } else if let Some(s) = &a.active {
            let _ = s.controls.send(cmd);
        }
    }

    fn auvren_stopped(&mut self) {
        let _ = self.handle_sync(
            CLIENT,
            "player.update",
            &json!({"player":"auvren",
            "state":"stopped","position_ms":0,"metadata":{},"source":null,"app":null,
            "context":null,"item":null,"queue":null}),
        );
    }

    pub fn auvren_event(&mut self, event: Event) {
        let Some(a) = self.auvren.as_mut() else {
            return;
        };
        match event {
            Event::Resolved(rid, answer) => {
                if !a.pending.remove(&rid) {
                    return;
                }
                match answer {
                    Err(e) => self.auvren_reply(rid, Err(e)),
                    Ok(Answer::Data(data)) => self.auvren_reply(rid, Ok(data)),
                    Ok(Answer::Play(file, data)) => {
                        let (controls, rx) = mpsc::channel();
                        let item = &data["now"];
                        let update = json!({"player":"auvren","state":"buffering",
                            "position_ms":0,"source":"local","app":"Auvren","context":item,
                            "item":item,"queue":{"index":0,"length":1,"shuffle":false,"repeat":"off"},
                            "metadata":{"title":item["title"],"artist":item["artists"][0]["name"],
                                "album":item["album"]["title"],"duration_ms":item["duration_ms"]}});
                        if a.player
                            .send(audio::Start {
                                rid,
                                file,
                                controls: rx,
                            })
                            .is_err()
                        {
                            self.auvren_reply(
                                rid,
                                Err(error("provider_unavailable", "Auvren player stopped")),
                            );
                            return;
                        }
                        a.active = Some(Session {
                            rid,
                            reference: item["ref"].clone(),
                            controls,
                        });
                        let _ = self.handle_sync(CLIENT, "player.update", &update);
                        self.auvren_reply(rid, Ok(data));
                    }
                }
            }
            Event::Progress(rid, state, position_ms) => {
                if a.active.as_ref().is_none_or(|s| s.rid != rid) {
                    return;
                }
                if state == PlayState::Stopped {
                    a.active = None;
                    self.auvren_stopped();
                } else {
                    let _ = self.handle_sync(
                        CLIENT,
                        "player.update",
                        &json!({
                        "player":"auvren","state":state,"position_ms":position_ms}),
                    );
                }
            }
            Event::Failed(rid, mut e) => {
                if a.active.as_ref().is_none_or(|s| s.rid != rid) {
                    return;
                }
                e["ref"] = a.active.take().unwrap().reference;
                log::warn!("Auvren: {}", e["message"]);
                let out = self.music.provider_error(CLIENT, &e);
                self.run_music(out);
                self.auvren_stopped();
            }
        }
    }
}
