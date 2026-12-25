//! Pair a delegation with a final transcript from the same user turn.
//! Neither transcript fragments nor a finished turn can initiate a request.
use crate::Daemon;
use std::time::{Duration, Instant};

const JOIN: Duration = Duration::from_millis(1100);

pub(super) struct Waiting {
    pub id: String,
    pub text: String,
    pub start: Instant,
}

#[derive(Default)]
pub(super) struct Turn {
    progress: bool,
    completed: bool,
    spoken: Option<(String, Instant)>,
    pending: Option<Waiting>,
}

impl Turn {
    pub fn progress(&mut self) {
        // input_transcript.added can precede turn.created.
        if self.completed && self.pending.is_none() {
            *self = Self::default();
        }
        self.progress = true;
    }

    pub fn finish(&mut self, text: &str, now: Instant) {
        self.completed = true;
        self.progress = false;
        let text = text.trim();
        self.spoken = (!text.is_empty() && text.len() <= 512).then(|| (text.to_owned(), now));
    }

    pub fn take(&mut self, now: Instant) -> Option<String> {
        self.spoken.take().and_then(|(text, at)| {
            (now.saturating_duration_since(at) < Duration::from_secs(5)).then_some(text)
        })
    }

    pub fn waiting_for_final(&self, open: bool) -> bool {
        !self.completed && (self.progress || open)
    }

    pub fn hold(&mut self, id: String, text: String) {
        self.pending = Some(Waiting {
            id,
            text,
            start: Instant::now(),
        });
    }

    /// The request was already carried out from the delegation itself.
    pub fn release(&mut self, id: &str) -> bool {
        self.pending.take_if(|w| w.id == id).is_some()
    }

    pub fn ready(&mut self, now: Instant) -> Option<Waiting> {
        let start = self.pending.as_ref()?.start;
        if self.completed || now.saturating_duration_since(start) >= JOIN {
            self.pending.take()
        } else {
            None
        }
    }
}

impl Daemon {
    pub(super) fn begin_voice_request(&mut self) {
        let prev = std::mem::take(&mut self.voice_request);
        if let Some(waiting) = prev.pending {
            // New speech ends the wait for the transcript, not the request.
            self.stop_waiting(waiting, None);
        } else if prev.progress && !prev.completed {
            self.voice_request.progress();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn only_a_complete_turn_can_fill_a_delegation_and_the_wait_is_bounded() {
        let mut turn = Turn::default();
        turn.progress();
        assert!(turn.waiting_for_final(true));
        turn.hold("id".into(), "Погода".into());
        let start = turn.pending.as_ref().unwrap().start;
        assert!(turn
            .ready(start + JOIN - Duration::from_millis(1))
            .is_none());
        assert_eq!(turn.ready(start + JOIN).unwrap().id, "id");
        assert!(turn.take(start + JOIN).is_none());
        turn.finish("Завтра", start + JOIN);
        assert!(turn.ready(start + JOIN).is_none());
        turn.progress();
        assert!(turn.take(start + JOIN).is_none());
        turn.finish("Послезавтра", start);
        assert_eq!(turn.take(start).as_deref(), Some("Послезавтра"));
        assert!(turn.take(start).is_none());
        turn.finish("Вечером", start);
        assert!(turn.take(start + Duration::from_secs(8)).is_none());
    }
}
