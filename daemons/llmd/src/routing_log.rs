//! Per-session latency measurements. No transcript, tool arguments, IDs or
//! device names are emitted. Deduplication lasts only until the next speech.
use std::{
    collections::{HashMap, HashSet},
    time::Instant,
};

mod journal;
pub(super) use journal::{eligible as safe_text, Journal};

#[derive(Default)]
pub(super) struct Trace {
    turn: usize,
    completed: bool,
    last_voice: Option<Instant>,
    requests: HashMap<String, Request>,
    current: Vec<String>,
    /// The changes made in this turn.
    done: HashSet<String>,
    /// The request of this turn that got only a short fact.
    told: Option<String>,
    awaiting_audio: Option<Request>,
    speaking: bool,
    preamble: bool,
}

struct Request {
    text: String,
    seq: usize,
    turn: usize,
    start: Instant,
    last_voice: Option<Instant>,
}

fn canonical(text: &str) -> String {
    let text = text.trim().trim_end_matches(['.', '!', '?']);
    text.trim().to_lowercase()
}

fn ms(now: Instant, start: Instant) -> u128 {
    now.saturating_duration_since(start).as_millis()
}

impl Trace {
    pub fn speech(&mut self) {
        self.turn += 1;
        self.completed = false;
        self.current.clear();
        self.done.clear();
        self.told = None;
        self.awaiting_audio = None;
        self.last_voice = None;
    }

    pub fn end(&mut self) {
        // turn.done may arrive after the tool request for this same turn.
        if self.completed {
            self.speech();
        }
        self.completed = true;
    }

    pub fn voice(&mut self, now: Instant) {
        self.last_voice = Some(now);
    }

    pub fn begin(&mut self, session: u64, seq: usize, id: &str, text: &str, now: Instant) -> bool {
        let canonical = canonical(text);
        if !canonical.is_empty() && self.current.contains(&canonical) {
            log::info!(
                "routing: session={session} seq={seq} turn={} duplicate=true",
                self.turn
            );
            return false;
        }
        let first = self.current.is_empty();
        if text.len() <= 512 && self.current.len() < 16 {
            self.current.push(canonical.clone());
        }
        let record = Request {
            text: canonical,
            seq,
            turn: self.turn,
            start: now,
            last_voice: self.last_voice,
        };
        log::info!(
            "routing: session={session} seq={seq} turn={} first={first} voice_to_request_ms={:?}",
            self.turn,
            self.last_voice.map(|t| ms(now, t))
        );
        self.requests.insert(id.to_owned(), record);
        true
    }

    /// Whether this change is new in this turn.
    pub fn first(&mut self, key: &str) -> bool {
        self.done.insert(key.to_owned())
    }

    pub fn told(&mut self, id: &str) {
        self.told = self.requests.get(id).map(|r| r.text.clone());
    }

    /// The same request after a mere fact: the voice needs more than that.
    /// Once per fact, or it could go on forever.
    pub fn wants_more(&mut self, text: &str) -> bool {
        self.told.take_if(|told| *told == canonical(text)).is_some()
    }

    /// The transcript covers the whole turn, so it explains only a lone request.
    pub fn only_request(&self) -> bool {
        self.current.len() < 2
    }

    /// A request of this turn has no result yet, or nobody has heard it.
    pub fn outstanding(&self) -> bool {
        self.awaiting_audio.is_some() || self.requests.values().any(|r| r.turn == self.turn)
    }

    /// The number of the user's turn.
    pub fn turn(&self) -> usize {
        self.turn
    }

    pub fn turn_of(&self, id: &str) -> Option<usize> {
        self.requests.get(id).map(|r| r.turn)
    }

    pub fn seq(&self, id: &str) -> Option<usize> {
        self.requests.get(id).map(|r| r.seq)
    }

    pub fn result(&mut self, session: u64, id: &str, spoken: bool, now: Instant) {
        if let Some(req) = self.requests.remove(id) {
            log::info!(
                "routing: session={session} seq={} turn={} result_ms={} silent={}",
                req.seq,
                req.turn,
                ms(now, req.start),
                !spoken
            );
            if spoken && req.turn == self.turn {
                self.preamble = self.speaking;
                self.awaiting_audio = Some(req);
            }
        }
    }

    pub fn assistant_turn(&mut self, speaking: bool) {
        self.speaking = speaking;
        self.preamble = false;
    }

    pub fn audio(&mut self, session: u64, now: Instant) {
        if self.preamble {
            return;
        }
        if let Some(req) = self.awaiting_audio.take() {
            log::info!("routing: session={session} seq={} turn={} result_audio_ms={} voice_to_audio_ms={:?}",req.seq,req.turn,ms(now,req.start),req.last_voice.map(|t|ms(now,t)));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn late_transcript_does_not_authorize_replay_or_count_a_preamble() {
        let mut t = Trace::default();
        let now = Instant::now();
        t.speech();
        t.voice(now);
        assert!(t.begin(1, 1, "original", "Погаси свет", now));
        t.end();
        t.assistant_turn(true);
        t.result(1, "original", true, now);
        assert!(!t.begin(1, 2, "retry", "погаси свет.", now));
        assert!(t.begin(1, 4, "different", "Подсветку выключи", now));
        assert!(t.begin(1, 5, "opposite", "Свет включи", now));
        t.audio(1, now);
        assert!(t.awaiting_audio.is_some());
        t.assistant_turn(false);
        t.assistant_turn(true);
        t.audio(1, now);
        assert!(t.awaiting_audio.is_none());
        // A change is made once a turn, a fact can be looked into once.
        assert!(t.first("light off") && !t.first("light off"));
        assert!(!t.wants_more("Свет включи"));
        t.told("opposite");
        assert!(!t.wants_more("Подсветку выключи"));
        assert!(t.wants_more("свет включи!") && !t.wants_more("Свет включи"));
        t.told("opposite");
        t.speech();
        assert!(!t.wants_more("Свет включи") && t.first("light off"));
        assert!(t.begin(1, 3, "second", "Погаси свет", now));
    }

    #[test]
    fn the_first_turn_counts_even_if_its_start_was_not_announced() {
        let mut t = Trace::default();
        let now = Instant::now();
        assert!(!t.outstanding());
        assert!(t.begin(1, 1, "one", "Таймер на пять минут", now));
        assert!(t.only_request() && t.outstanding());
        assert!(!t.begin(1, 2, "two", "Таймер на пять минут", now));
        assert!(t.begin(1, 3, "three", "И погромче", now));
        assert!(!t.only_request());
        t.result(1, "one", false, now);
        t.result(1, "three", true, now);
        assert!(t.outstanding(), "nobody has heard the result");
        t.audio(1, now);
        assert!(!t.outstanding());
    }
}
