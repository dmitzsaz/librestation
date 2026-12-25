//! Boundary between the live conversation and a paired thinking service.
//! The adapter owns transport, identity, replay and delivery receipts.
use super::{Answer, DeviceCall};
use serde_json::Value;
use std::sync::{atomic::AtomicBool, Arc};
use std::time::Instant;

mod agent;
pub use agent::cli;

pub enum Action {
    /// Hand the request to the built-in thinker: explicit station routing, no
    /// connection before sending, or an agent error before any station tool call.
    Local {
        text: String,
        context: &'static str,
    },
    Progress(String),
    Done(Answer),
}

pub struct Reply {
    pub gen: u64,
    pub id: Option<String>,
    pub action: Action,
}

pub trait Backend {
    fn status(&self) -> Value;
    fn connected(&self) -> bool;
    fn voice(&self) -> &'static str;
    fn question_context(&self) -> Option<String>;
    /// What was said at the speaker. The next request comes with it.
    fn hear(&mut self, user: bool, text: &str, now: Instant);
    /// It works on a request and cannot take another one.
    fn busy(&self) -> bool;
    fn new_turn(&mut self);
    /// Return an immediate decision, or deliver the result via poll.
    fn dispatch(
        &mut self,
        gen: u64,
        id: Option<String>,
        text: &str,
        cancelled: Arc<AtomicBool>,
    ) -> Option<Reply>;
    fn poll(&mut self, now: Instant) -> Vec<Reply>;
    fn take_notice(&mut self) -> Option<String>;
    fn finish_notice(&mut self, handled: bool);
}

pub fn load(device: DeviceCall) -> Result<Option<Box<dyn Backend>>, String> {
    Ok(agent::Client::load(device)?.map(|c| Box::new(c) as Box<dyn Backend>))
}
