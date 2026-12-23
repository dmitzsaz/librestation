//! The conversation backend. [`crate::gptlive`] is the real one (GPT-Live over WebRTC: the
//! server detects turns itself); [`LoopbackSession`] stands in offline: it "hears" the user
//! with a local VAD and answers with a short chime, which exercises the whole state machine
//! (focus, ring, playback) without a network.

use crate::audio::{Vad, VadEvent};

/// Model-to-client action. Only a delegation or a tool call can invoke it.
pub const END_SESSION: &str = "end_session";

/// What a session reports back.
#[derive(Debug, Clone, PartialEq)]
pub enum SessionEvent {
    /// Model id as reported by the service, which may differ from the requested alias.
    Model(String),
    /// Connected; audio sent before this was buffered and is delivered now.
    Ready,
    /// The user started speaking (the server's turn detection).
    UserSpeaking,
    /// Recognition progressed. Never forward a partial transcript as a request.
    InputProgress,
    /// The user's turn ended, with its transcript (may be empty).
    UserTurn(String),
    /// The assistant started an answer.
    AssistantSpeaking,
    /// GPT-Live's time ranges cover fragments, sometimes only part of a word.
    OutputText {
        start_ms: u64,
        end_ms: u64,
        text: String,
    },
    /// The assistant finished an answer (its transcript). Audio may still be playing.
    AssistantTurn(String),
    /// Assistant audio, mono S16 at [`LiveSession::output_rate`].
    Audio(Vec<i16>),
    /// The voice hands a request to us ("delegation"): answer with
    /// [`LiveSession::append`] and the same id.
    Delegation { id: String, text: String },
    /// End now, without playing a farewell or waiting for quiet.
    EndSession,
    /// GPT-Live stopped generation. Do not retry the request or deliver its delegation.
    ContentFiltered,
    /// The session ended (by the server or a broken connection).
    Closed(String),
}

/// Where appended text goes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Channel {
    /// Said aloud now (or the answer to a delegation).
    Speak,
    /// Background knowledge, never read out.
    Silent,
}

pub trait LiveSession: Send {
    /// Microphone: mono S16 at 16 kHz.
    fn send_audio(&mut self, pcm: &[i16]);
    fn poll(&mut self) -> Vec<SessionEvent>;
    fn output_rate(&self) -> u32;
    /// Text for the voice; with `delegation` it answers that hand-off.
    fn append(&mut self, text: &str, channel: Channel, delegation: Option<&str>);
    fn close(&mut self);
}

pub trait SessionFactory: Send {
    /// Applies to subsequent sessions, leaving the current conversation intact.
    fn configure(&mut self, _voice: &str, _instructions: String) {}
    /// Starts a session; it connects in the background and reports [`SessionEvent::Ready`].
    /// `brief`: trusted facts and rules present from the first moment.
    fn open(&mut self, brief: &str) -> Result<Box<dyn LiveSession>, String>;
}

pub struct LoopbackFactory;

impl SessionFactory for LoopbackFactory {
    fn open(&mut self, _brief: &str) -> Result<Box<dyn LiveSession>, String> {
        Ok(Box::new(LoopbackSession::default()))
    }
}

#[derive(Default)]
pub struct LoopbackSession {
    ready_sent: bool,
    vad: Vad,
    pending: Vec<SessionEvent>,
    closed: bool,
}

impl LiveSession for LoopbackSession {
    fn send_audio(&mut self, pcm: &[i16]) {
        if self.closed {
            return;
        }
        match self.vad.feed(pcm) {
            Some(VadEvent::Start) => self.pending.push(SessionEvent::UserSpeaking),
            Some(VadEvent::EndAfter(800)) => {
                self.pending.push(SessionEvent::UserTurn(String::new()));
                self.append("", Channel::Speak, None);
            }
            _ => {}
        }
    }
    fn poll(&mut self) -> Vec<SessionEvent> {
        if !self.ready_sent {
            self.ready_sent = true;
            self.pending.insert(0, SessionEvent::Ready);
        }
        std::mem::take(&mut self.pending)
    }
    fn output_rate(&self) -> u32 {
        24000
    }
    fn append(&mut self, _text: &str, channel: Channel, _delegation: Option<&str>) {
        if !self.closed && channel == Channel::Speak {
            self.pending.push(SessionEvent::AssistantSpeaking);
            self.pending
                .push(SessionEvent::Audio(chime(self.output_rate())));
            self.pending
                .push(SessionEvent::AssistantTurn("(chime)".into()));
        }
    }
    fn close(&mut self) {
        self.closed = true;
        self.pending.clear();
    }
}

fn chime(rate: u32) -> Vec<i16> {
    let r = rate as f32;
    (0..(rate as usize * 6 / 10))
        .map(|i| {
            let t = i as f32 / r;
            let f = if t < 0.3 { 660.0 } else { 880.0 };
            let env = (t * 20.0).min(1.0) * ((0.6 - t) * 20.0).clamp(0.0, 1.0);
            (env * 0.2 * (2.0 * std::f32::consts::PI * f * t).sin() * 32767.0) as i16
        })
        .collect()
}
