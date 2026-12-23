//! Route a voice delegation once. Keep the built-in thinker available while
//! an optional external backend connects, changes profile or goes offline.
use crate::{external, persona, timer, Answer, Channel, Daemon, Input, Msg, Turn};
use serde_json::{json, Value};
use std::sync::atomic::Ordering;
use std::time::Instant;

impl Daemon {
    pub(super) fn thinker_status(&self) -> Value {
        if let Some(backend) = &self.external {
            return backend.status();
        }
        let backend = self.thinker.as_ref().map(|_| "codex");
        json!({"backend":backend, "active_backend":backend, "fallback":false})
    }

    pub(super) fn reload_thinker(&mut self) -> Result<Value, String> {
        let local = self.thinker.as_ref().ok_or("thinker requires gpt-live")?;
        if self.session.is_some() {
            self.reload_after_session = true;
            return Ok(json!({"reload":"after_session"}));
        }
        self.reload_after_session = false;
        // Never keep a previously paired agent active on a failed profile change.
        self.external = None;
        let result = external::load(local.device.clone()).map(|backend| self.external = backend);
        self.api.emit("thinker.changed", Value::Null);
        result.map(|_| self.thinker_status())
    }

    pub(super) fn new_turn(&mut self) {
        if let Some(backend) = &mut self.external {
            backend.new_turn();
        }
    }

    pub(super) fn think(&mut self, id: Option<String>, text: String) {
        self.weather.request(&text);
        self.input(Input::DelegationStarted);
        // Parse direct commands once, before any provider can rewrite the request.
        let direct = id.as_ref().and_then(|_| timer::Direct::parse(&text));
        if let Some(backend) = &mut self.external {
            if direct.is_none() {
                if let Some(reply) = backend.dispatch(self.gen, id, &text, self.cancelled.clone()) {
                    self.external_reply(reply);
                }
                return;
            }
            backend.new_turn();
        }
        self.think_local(id, text, "", direct);
    }

    pub(super) fn poll_thinker(&mut self, now: Instant) {
        if self.reload_after_session && self.session.is_none() {
            if let Err(e) = self.reload_thinker() {
                log::warn!("thinker reload: {e}");
            }
        }
        if let Some(backend) = &mut self.external {
            let connected = backend.connected();
            let replies = backend.poll(now);
            if connected != backend.connected() {
                self.api.emit("thinker.changed", Value::Null);
            }
            for reply in replies {
                self.external_reply(reply);
            }
        }
    }

    fn external_reply(&mut self, reply: external::Reply) {
        let Some(session) = self.session.as_mut().filter(|_| self.gen == reply.gen) else {
            return;
        };
        match reply.action {
            external::Action::Local { text, context } => {
                self.think_local(reply.id, text, context, None)
            }
            external::Action::Progress(text) => session.append(&text, Channel::Speak, None),
            external::Action::Done(answer) => self.on_thought(reply.gen, reply.id, Ok(answer)),
        }
    }

    fn think_local(
        &mut self,
        id: Option<String>,
        text: String,
        extra: &str,
        direct: Option<timer::Direct>,
    ) {
        let (tx, gen) = (self.tx.clone(), self.gen);
        let Some(t) = self.thinker.clone() else {
            let _ = tx.send(Msg::Thought {
                gen,
                id,
                result: Ok(Answer::Speak(
                    "No thinking backend is connected. Say that you cannot do this right now."
                        .into(),
                )),
            });
            return;
        };
        let recent: Vec<Turn> = self.history.iter().cloned().collect();
        let context = format!("{}{}{extra}", persona(&self.cfg), self.place_text());
        let mcp = self.mcp.snapshot();
        let cancelled = self.cancelled.clone();
        std::thread::spawn(move || {
            let started = Instant::now();
            if cancelled.load(Ordering::Acquire) {
                return;
            }
            let result = match direct {
                Some(command) => Ok(Answer::Speak(command.run(&t.device))),
                None => t.answer(&text, &recent, &context, &mcp, &cancelled),
            };
            if !cancelled.load(Ordering::Acquire) {
                log::info!(
                    "thinker: {:.1}s success={}",
                    started.elapsed().as_secs_f32(),
                    result.is_ok()
                );
                let _ = tx.send(Msg::Thought { gen, id, result });
            }
        });
    }
}
