//! Conversation state machine (pure; the daemon feeds it events and executes its commands).
//!
//! A conversation is one live session: opened on activation, kept while the user and the
//! assistant talk (the server detects turns), closed after a pause, on cancel, mic mute or
//! when the session breaks.

use serde::Serialize;
use std::time::{Duration, Instant};

/// A server-side speech start can go unmatched. Keep the local evidence
/// separate from the server signal, so a duplicate start cannot extend it.
struct UserSpeech {
    started: Instant,
    last_active: Instant,
    last_progress: Option<Instant>,
    loud_samples: usize,
}

impl UserSpeech {
    fn new(now: Instant) -> Self {
        Self {
            started: now,
            last_active: now,
            last_progress: None,
            loud_samples: 0,
        }
    }

    fn last_evidence(&self) -> Instant {
        self.last_progress
            .unwrap_or(self.started)
            .max(self.last_active)
    }
}

/// A tool already returned. The short spoken preamble may still be playing.
#[derive(Default)]
struct Delivery {
    preamble: bool,
    quiet_since: Option<Instant>,
}

#[derive(Debug, PartialEq, Eq)]
pub enum Timeout {
    Idle,
    UserSilence,
    UserTurnLimit,
    RequestReadback,
    ReadbackFailed,
    Answer,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum State {
    #[default]
    Idle,
    /// Session being set up; the microphone is already buffered.
    Connecting,
    Listening,
    /// The user finished, or a delegation is being worked on: waiting for the answer.
    Thinking,
    Speaking,
}

impl State {
    pub fn ring(self) -> Cmd {
        Cmd::Ring(match self {
            Self::Idle => "idle",
            Self::Connecting | Self::Listening => "listening",
            Self::Thinking => "processing",
            Self::Speaking => "speaking",
        })
    }
}

#[derive(Debug, Clone, PartialEq)]
pub enum Input {
    /// Wake word or button.
    Activate,
    Cancel,
    MicMuted(bool),
    Ready,
    UserSpeaking,
    UserTurn,
    AssistantSpeaking,
    AnswerAudio,
    AssistantTurn,
    PlaybackFinished,
    DelegationStarted,
    DelegationDone,
    /// The conversation has been quiet for too long (decided by the daemon).
    IdleTimeout,
    /// The voice said the conversation is over.
    Finished,
    /// Session closed, setup failed, voice input lost: `true` = an error.
    Closed(bool),
}

#[derive(Debug, Clone, PartialEq)]
pub enum Cmd {
    Ring(&'static str),
    AcquireFocus,
    ReleaseFocus,
    OpenSession,
    CloseSession,
    StopPlayback,
}

#[derive(Default)]
pub struct Assistant {
    pub state: State,
    mic_muted: bool,
    /// The current answer is complete (its audio may still be playing).
    answer_done: bool,
    pending_delegations: u32,
    speech: Option<UserSpeech>,
    delivery: Option<Delivery>,
    sentence_ended: bool,
    readback_only: bool,
    waiting_since: Option<Instant>,
}

impl Assistant {
    fn end(&mut self, error: bool) -> Vec<Cmd> {
        self.state = State::Idle;
        self.pending_delegations = 0;
        self.delivery = None;
        self.readback_only = false;
        self.speech = None;
        self.waiting_since = None;
        vec![
            Cmd::StopPlayback,
            Cmd::CloseSession,
            Cmd::ReleaseFocus,
            Cmd::Ring(if error { "error" } else { "idle" }),
        ]
    }

    fn go(&mut self, s: State) -> Vec<Cmd> {
        if self.state == s {
            return vec![];
        }
        self.state = s;
        self.waiting_since = None;
        // A delegation or an answer can arrive before (or instead of) turn.done.
        self.speech = None;
        vec![s.ring()]
    }

    pub fn delegations(&self) -> u32 {
        self.pending_delegations
    }

    fn awaiting_result(&self) -> bool {
        self.pending_delegations != 0 || self.delivery.is_some()
    }

    pub fn user_speaking(&self) -> bool {
        self.speech.is_some()
    }

    pub fn input_progress(&mut self, now: Instant) {
        if self.state != State::Listening || self.pending_delegations != 0 {
            return;
        }
        self.readback_only = false;
        // The first fragment can precede turn.created. Only the time is useful.
        let speech = self.speech.get_or_insert_with(|| UserSpeech::new(now));
        if speech.last_progress.is_none() {
            log::info!("voice: input transcription started");
        }
        speech.last_progress = Some(now);
    }

    pub fn transcription_started(&self) -> bool {
        self.speech
            .as_ref()
            .is_some_and(|s| s.last_progress.is_some())
    }

    /// The service may join "one moment" and the result in one voice
    /// turn. A new sentence after the result is eligible for delivery.
    /// Still require loud audio before cancelling the silent-result timer.
    pub fn output_fragment(&mut self, text: &str) -> bool {
        let text = text.trim();
        if text.is_empty() {
            return false;
        }
        // The preamble can end while the local lookup is still in flight.
        // Keep only a boundary bit, never any part of the transcript.
        let new_sentence = self.sentence_ended && text.chars().any(char::is_alphanumeric);
        self.sentence_ended = text.ends_with(['.', '!', '?', '…']);
        if let Some(d) = self
            .delivery
            .as_mut()
            .filter(|d| d.preamble && new_sentence)
        {
            d.preamble = false;
            return true;
        }
        false
    }

    pub fn readback_only(&self) -> bool {
        self.readback_only
    }

    /// Observe the selected, gained network microphone. After a short pause,
    /// send digital silence in place of low background noise to help
    /// the remote VAD end the turn. Pass returning speech from its first block.
    pub fn quiet_mic(&mut self, now: Instant, pcm: &[i16], rate: u32) -> bool {
        let Some(speech) = &mut self.speech else {
            return false;
        };
        // -50 dBFS RMS. Require 60 ms so a single click cannot keep a call open.
        if crate::rms(pcm) >= 104.0 {
            speech.loud_samples += pcm.len();
            if speech.loud_samples >= rate as usize * 60 / 1000 {
                speech.last_active = now;
            }
            return false;
        }
        speech.loud_samples = 0;
        // Give the remote endpointer more than one second of clean silence
        // within our three-second limit. Recognition lag must not delay this.
        now.duration_since(speech.last_active) >= Duration::from_millis(800)
    }

    pub fn timeout(
        &mut self,
        now: Instant,
        playing: bool,
        idle: Duration,
        answer: Duration,
    ) -> Option<Timeout> {
        if self.state == State::Connecting || playing || self.pending_delegations != 0 {
            self.waiting_since = None;
            if let Some(d) = &mut self.delivery {
                d.quiet_since = None;
            }
            return None;
        }
        if let Some(d) = &mut self.delivery {
            let elapsed = now.duration_since(*d.quiet_since.get_or_insert(now));
            if elapsed < Duration::from_secs(3) {
                return None;
            }
            if self.readback_only {
                return Some(Timeout::ReadbackFailed);
            }
            self.readback_only = true;
            d.preamble = false;
            d.quiet_since = Some(now);
            return Some(Timeout::RequestReadback);
        }
        match self.state {
            State::Listening => {
                if let Some(speech) = &self.speech {
                    if now.duration_since(speech.last_evidence()) >= Duration::from_secs(3) {
                        return Some(Timeout::UserSilence);
                    }
                    // Continuous noise can also hold the local energy detector open.
                    return (now.duration_since(speech.started) >= Duration::from_secs(60))
                        .then_some(Timeout::UserTurnLimit);
                }
                (now.duration_since(*self.waiting_since.get_or_insert(now)) >= idle)
                    .then_some(Timeout::Idle)
            }
            // Speaking can also stall if the final control event is lost.
            State::Thinking | State::Speaking => {
                (now.duration_since(*self.waiting_since.get_or_insert(now)) >= answer)
                    .then_some(Timeout::Answer)
            }
            State::Idle | State::Connecting => None,
        }
    }

    pub fn can_announce(&self, blocked: bool) -> bool {
        self.state == State::Idle && !self.mic_muted && !blocked
    }

    pub fn input(&mut self, i: Input) -> Vec<Cmd> {
        use Input::*;
        use State::*;
        if matches!(i, UserSpeaking | Activate | DelegationStarted) {
            self.sentence_ended = false;
        }
        if i == UserSpeaking
            || (i == Activate && self.state != Thinking)
            || (i == UserTurn && self.state == Listening)
        {
            self.delivery = None;
            self.readback_only = false;
        }
        match (self.state, i) {
            (_, MicMuted(m)) => {
                self.mic_muted = m;
                if m && self.state != Idle {
                    return self.end(false);
                }
                vec![]
            }
            (Idle, Activate) if !self.mic_muted => {
                self.state = Connecting;
                vec![Cmd::AcquireFocus, Cmd::Ring("listening"), Cmd::OpenSession]
            }
            (Idle, _) => vec![],
            (_, Cancel) | (_, Finished) => self.end(false),
            (_, Closed(error)) => self.end(error),
            // A press while it talks: stop talking and listen.
            (Speaking, Activate) => {
                let mut c = vec![Cmd::StopPlayback];
                c.extend(self.go(Listening));
                c
            }
            (Listening, Activate) => {
                self.waiting_since = None;
                vec![]
            }
            (_, Activate) => vec![],
            // assistant.say can reach the thinker before the voice session is ready.
            (_, DelegationStarted) => {
                // A typed request after a finished readback gets its own one.
                if self.delivery.take().is_none() {
                    self.readback_only = false;
                }
                self.pending_delegations += 1;
                if self.state == Listening {
                    return self.go(Thinking);
                }
                vec![]
            }
            (_, DelegationDone) if self.pending_delegations != 0 => {
                self.pending_delegations -= 1;
                if self.pending_delegations == 0
                    && matches!(self.state, Connecting | Speaking | Thinking)
                {
                    self.delivery = Some(Delivery {
                        preamble: self.state == Speaking,
                        ..Delivery::default()
                    });
                }
                vec![]
            }
            (Connecting, Ready) if self.awaiting_result() => self.go(Thinking),
            (Connecting, Ready) => {
                self.state = Listening;
                vec![]
            }
            (Connecting, _) => vec![],
            // The user talks over the answer: the server stops it, drop what is buffered.
            (_, UserSpeaking) => {
                let mut c = vec![];
                if self.state == Speaking {
                    c.push(Cmd::StopPlayback);
                }
                c.extend(self.go(Listening));
                self.waiting_since = None;
                self.speech
                    .get_or_insert_with(|| UserSpeech::new(Instant::now()));
                c
            }
            (Listening, UserTurn) => self.go(Thinking),
            (_, event @ (AssistantSpeaking | AnswerAudio)) => {
                if event == AssistantSpeaking {
                    if let Some(d) = &mut self.delivery {
                        d.preamble = false;
                    }
                } else if self.delivery.as_ref().is_some_and(|d| !d.preamble) {
                    self.delivery = None;
                }
                if self.state != Speaking || event == AssistantSpeaking {
                    self.answer_done = false;
                }
                self.go(Speaking)
            }
            (_, AssistantTurn) => {
                self.answer_done = true;
                vec![]
            }
            (Speaking, PlaybackFinished) if self.answer_done => {
                self.sentence_ended = false;
                if let Some(d) = &mut self.delivery {
                    d.preamble = false;
                }
                self.go(if self.awaiting_result() {
                    Thinking
                } else {
                    Listening
                })
            }
            (Listening, IdleTimeout) => self.end(false),
            (Speaking, IdleTimeout) => self.go(Listening),
            _ => vec![],
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use Input::*;

    fn talking() -> (Assistant, Instant) {
        let mut a = Assistant::default();
        a.input(Activate);
        a.input(Ready);
        a.input(UserSpeaking);
        let start = a.speech.as_ref().unwrap().started;
        (a, start)
    }

    fn timeout(a: &mut Assistant, now: Instant) -> Option<Timeout> {
        a.timeout(now, false, Duration::from_secs(3), Duration::from_secs(20))
    }

    #[test]
    fn typed_delegation_can_start_and_finish_before_ready() {
        for early_reply in [false, true] {
            let mut a = Assistant::default();
            let start = Instant::now();
            let at = |s| start + Duration::from_secs(s);
            a.input(Activate);
            a.input(DelegationStarted);
            if early_reply {
                a.input(DelegationDone);
            }
            assert_eq!(timeout(&mut a, at(0)), None);
            assert_eq!(timeout(&mut a, at(4)), None);
            a.input(Ready);
            assert_eq!(a.state, State::Thinking);
            assert_eq!(timeout(&mut a, at(4)), None);
            if !early_reply {
                assert_eq!(timeout(&mut a, at(8)), None);
                a.input(DelegationDone);
                assert_eq!(timeout(&mut a, at(8)), None);
            }
            assert_eq!(a.delegations(), 0);
            assert_eq!(timeout(&mut a, at(11)), Some(Timeout::RequestReadback));
        }
    }

    #[test]
    fn missing_user_end_frees_focus_and_allows_next_wake() {
        let (mut a, t) = talking();
        let at = |ms| t + Duration::from_millis(ms);
        let background = [65; 512]; // -54 dBFS
        assert!(!a.quiet_mic(at(799), &background, 16000));
        assert!(a.quiet_mic(at(800), &background, 16000));
        // A click and a repeated start do not keep the session alive.
        assert!(!a.quiet_mic(at(2500), &[1024; 512], 16000));
        a.input(UserSpeaking);
        assert!(a.quiet_mic(at(2600), &background, 16000));
        assert_eq!(timeout(&mut a, at(2999)), None);
        assert_eq!(timeout(&mut a, at(3000)), Some(Timeout::UserSilence));
        let c = a.input(Closed(true));
        assert!(c.contains(&Cmd::Ring("error")));
        assert!(c.contains(&Cmd::ReleaseFocus) && c.contains(&Cmd::CloseSession));
        assert!(!a.user_speaking());
        assert!(a.input(Activate).contains(&Cmd::OpenSession));
        a.input(Ready);
        assert!(!a.quiet_mic(at(4000), &background, 16000));
        assert_eq!(timeout(&mut a, at(4000)), None);
        assert_eq!(timeout(&mut a, at(7000)), Some(Timeout::Idle));
    }

    #[test]
    fn third_request_after_two_tools_gets_time_for_recognition() {
        let (mut a, t) = talking();
        for _ in 0..2 {
            a.input(DelegationStarted);
            a.input(UserTurn);
            a.input(AssistantSpeaking);
            a.input(AssistantTurn);
            a.input(PlaybackFinished);
            a.input(DelegationDone);
            a.input(AssistantSpeaking);
            a.input(AnswerAudio);
            a.input(AssistantTurn);
            a.input(PlaybackFinished);
            assert_eq!(a.state, State::Listening);
            assert!(!a.transcription_started());
            a.input(UserSpeaking);
        }
        a.input_progress(t + Duration::from_millis(2600));
        assert!(a.transcription_started());
        assert_eq!(timeout(&mut a, t + Duration::from_secs(3)), None);
        assert!(a.quiet_mic(t + Duration::from_secs(3), &[32; 512], 16000));
        // Progress at 2.6 s moved the three-second limit, so the turn can still complete.
        assert_eq!(a.input(UserTurn), vec![Cmd::Ring("processing")]);
        assert!(!a.transcription_started());
        a.input_progress(t + Duration::from_secs(4));
        assert!(!a.user_speaking());
        assert_eq!(a.input(DelegationStarted), vec![]);
        assert_eq!(a.delegations(), 1);
    }

    #[test]
    fn progress_before_created_is_bounded_and_never_delegates() {
        let mut a = Assistant::default();
        let t = Instant::now();
        a.input(Activate);
        a.input(Ready);
        a.input_progress(t);
        a.input(UserSpeaking);
        a.input_progress(t + Duration::from_secs(1));
        assert_eq!(timeout(&mut a, t + Duration::from_millis(3999)), None);
        assert_eq!(
            timeout(&mut a, t + Duration::from_secs(4)),
            Some(Timeout::UserSilence)
        );
        assert_eq!(a.state, State::Listening);
        assert_eq!(a.delegations(), 0);
        a.input_progress(t + Duration::from_secs(60));
        assert_eq!(
            timeout(&mut a, t + Duration::from_secs(60)),
            Some(Timeout::UserTurnLimit)
        );
    }

    #[test]
    fn silent_completed_result_gets_one_readback_without_another_action() {
        let (mut a, t) = talking();
        a.input(DelegationStarted);
        assert_eq!(timeout(&mut a, t + Duration::from_secs(20)), None);
        a.input(DelegationDone);
        let at = |s: u64| t + Duration::from_secs(20 + s);
        assert_eq!(timeout(&mut a, at(0)), None);
        // Control events without real audio do not satisfy the watchdog.
        a.input(AssistantSpeaking);
        a.input(AssistantTurn);
        a.input(PlaybackFinished);
        assert_eq!(a.state, State::Thinking);
        assert_eq!(timeout(&mut a, at(3)), Some(Timeout::RequestReadback));
        assert!(a.readback_only());
        assert_eq!(a.delegations(), 0);
        assert_eq!(timeout(&mut a, at(5)), None);
        assert_eq!(timeout(&mut a, at(6)), Some(Timeout::ReadbackFailed));
        a.input(Closed(true));
        assert!(!a.readback_only());
    }

    #[test]
    fn the_request_after_a_finished_readback_gets_its_own() {
        let (mut a, t) = talking();
        let at = |s| t + Duration::from_secs(s);
        for start in [0, 10] {
            a.input(DelegationStarted);
            a.input(DelegationDone);
            assert_eq!(timeout(&mut a, at(start)), None);
            assert_eq!(
                timeout(&mut a, at(start + 3)),
                Some(Timeout::RequestReadback)
            );
            for event in [AnswerAudio, AssistantTurn, PlaybackFinished] {
                a.input(event);
            }
        }
        // Speech can be recognised before the service reports the new turn.
        assert!(a.readback_only());
        a.input_progress(at(20));
        assert!(!a.readback_only());
    }

    #[test]
    fn new_speech_cancels_a_pending_readback() {
        let (mut a, t) = talking();
        a.input(DelegationStarted);
        a.input(DelegationDone);
        assert_eq!(timeout(&mut a, t), None);
        a.input(UserSpeaking);
        a.input_progress(t + Duration::from_secs(2));
        assert_eq!(timeout(&mut a, t + Duration::from_secs(3)), None);
        assert!(!a.readback_only());
        assert!(a.user_speaking());
    }

    #[test]
    fn forecast_after_an_already_spoken_intro_does_not_trigger_readback() {
        let (mut a, t) = talking();
        a.input(DelegationStarted);
        a.input(AssistantSpeaking);
        a.input(AnswerAudio);
        assert!(!a.output_fragment("Смотрю погоду в Лондоне."));
        a.input(DelegationDone);
        // A quiet gap generates playback checks on every tick, even
        // before turn.done. It is not a new voice turn.
        for _ in 0..10 {
            a.input(PlaybackFinished);
        }
        assert!(a.output_fragment("В Лондоне"));
        a.input(AnswerAudio);
        a.input(AssistantTurn);
        a.input(PlaybackFinished);
        assert_eq!(a.state, State::Listening);
        assert!(!a.awaiting_result());
        assert_eq!(timeout(&mut a, t), None);
    }

    #[test]
    fn preamble_and_result_can_share_a_voice_turn() {
        for audible in [true, false] {
            let (mut a, t) = talking();
            a.input(DelegationStarted);
            a.input(AssistantSpeaking);
            a.input(DelegationDone);
            assert!(!a.output_fragment("Сейчас посмотрю"));
            a.input(AnswerAudio);
            assert!(!a.output_fragment("."));
            assert!(!a.output_fragment(" "));
            a.input(PlaybackFinished);
            assert!(a.output_fragment("В городе"));
            if audible {
                a.input(AnswerAudio);
            }
            a.input(AssistantTurn);
            a.input(PlaybackFinished);
            assert_eq!(
                a.state,
                if audible {
                    State::Listening
                } else {
                    State::Thinking
                }
            );
            assert_eq!(timeout(&mut a, t), None);
            if !audible {
                assert_eq!(
                    timeout(&mut a, t + Duration::from_secs(3)),
                    Some(Timeout::RequestReadback)
                );
            }
        }
    }

    #[test]
    fn preamble_is_not_the_result_and_barge_in_cancels_the_reminder() {
        let (mut a, t) = talking();
        a.input(DelegationStarted);
        a.input(AssistantSpeaking);
        a.input(DelegationDone);
        a.input(AnswerAudio);
        a.input(AssistantTurn);
        let at = |s| t + Duration::from_secs(s);
        assert_eq!(a.timeout(at(6), true, Duration::ZERO, Duration::ZERO), None);
        a.input(PlaybackFinished);
        assert_eq!(a.state, State::Thinking);
        assert_eq!(timeout(&mut a, at(7)), None);
        assert_eq!(timeout(&mut a, at(10)), Some(Timeout::RequestReadback));
        a.input(AssistantSpeaking);
        a.input(AnswerAudio);
        assert_eq!(timeout(&mut a, at(14)), None);
        assert!(a.readback_only());
        a.input(UserSpeaking);
        assert!(!a.readback_only());
        assert_eq!(a.state, State::Listening);
    }

    #[test]
    fn three_seconds_of_silence_count_from_last_speech() {
        let (mut a, t) = talking();
        let at = |ms| t + Duration::from_millis(ms);
        for ms in [2850, 2882, 2914] {
            assert!(!a.quiet_mic(at(ms), &[190; 512], 16000));
        }
        assert_eq!(timeout(&mut a, at(3000)), None);
        assert_eq!(timeout(&mut a, at(5913)), None);
        assert_eq!(timeout(&mut a, at(5914)), Some(Timeout::UserSilence));
    }

    #[test]
    fn resumed_speech_extends_turn_but_constant_noise_is_bounded() {
        for rate in [16000, 48000] {
            let (mut a, t) = talking();
            let block = vec![190; rate as usize / 50];
            for n in 1..=3000 {
                let now = t + Duration::from_millis(n * 20);
                if n < 125 {
                    a.quiet_mic(now, &[0; 320], rate);
                } else {
                    assert!(!a.quiet_mic(now, &block, rate));
                }
                let expected = (n == 3000).then_some(Timeout::UserTurnLimit);
                assert_eq!(timeout(&mut a, now), expected);
            }
        }
    }

    #[test]
    fn reply_or_delegation_also_finishes_user_speech() {
        for event in [AssistantSpeaking, AnswerAudio, DelegationStarted] {
            let (mut a, t) = talking();
            a.input(event);
            assert!(!a.user_speaking());
            if a.delegations() != 0 {
                assert_eq!(timeout(&mut a, t + Duration::from_secs(65)), None);
                a.input(DelegationDone);
                a.input(AnswerAudio);
            }
            a.input(AssistantTurn);
            a.input(PlaybackFinished);
            assert_eq!(a.state, State::Listening);
            assert_eq!(timeout(&mut a, t + Duration::from_secs(70)), None);
            assert_eq!(
                timeout(&mut a, t + Duration::from_secs(73)),
                Some(Timeout::Idle)
            );
        }
    }

    #[test]
    fn missing_answer_end_only_times_out_after_playback_stops() {
        let (mut a, t) = talking();
        a.input(UserTurn);
        a.input(AssistantSpeaking);
        assert_eq!(timeout(&mut a, t), None);
        let silent = t + Duration::from_secs(45);
        assert_eq!(
            a.timeout(silent, true, Duration::ZERO, Duration::ZERO),
            None
        );
        assert_eq!(timeout(&mut a, silent), None);
        assert_eq!(
            timeout(&mut a, silent + Duration::from_secs(20)),
            Some(Timeout::Answer)
        );
        a.input(IdleTimeout);
        assert_eq!(a.state, State::Listening);
    }

    #[test]
    fn conversation_round_trip() {
        let mut a = Assistant::default();
        assert_eq!(
            a.input(Activate),
            vec![Cmd::AcquireFocus, Cmd::Ring("listening"), Cmd::OpenSession]
        );
        assert_eq!(a.state, State::Connecting);
        assert!(a.input(UserSpeaking).is_empty()); // still connecting
        a.input(Ready);
        assert_eq!(a.state, State::Listening);
        a.input(UserSpeaking);
        assert_eq!(a.input(UserTurn), vec![Cmd::Ring("processing")]);
        assert_eq!(a.input(AnswerAudio), vec![Cmd::Ring("speaking")]);
        assert!(a.input(PlaybackFinished).is_empty()); // answer not complete yet
        a.input(AssistantTurn);
        assert_eq!(a.input(PlaybackFinished), vec![Cmd::Ring("listening")]);
        // A second turn in the same session, then silence ends it.
        a.input(UserSpeaking);
        a.input(UserTurn);
        a.input(AssistantSpeaking);
        a.input(AssistantTurn);
        a.input(PlaybackFinished);
        let c = a.input(IdleTimeout);
        assert!(
            c.contains(&Cmd::CloseSession)
                && c.contains(&Cmd::ReleaseFocus)
                && c.contains(&Cmd::Ring("idle"))
        );
        assert_eq!(a.state, State::Idle);
    }

    #[test]
    fn delegation_keeps_the_session_and_barge_in() {
        let mut a = Assistant::default();
        a.input(Activate);
        a.input(Ready);
        a.input(UserTurn);
        a.input(DelegationStarted);
        a.input(AssistantSpeaking); // "one moment"
        a.input(AssistantTurn);
        assert_eq!(a.input(PlaybackFinished), vec![Cmd::Ring("processing")]);
        a.input(DelegationDone);
        a.input(AnswerAudio);
        // User interrupts the answer.
        assert_eq!(
            a.input(UserSpeaking),
            vec![Cmd::StopPlayback, Cmd::Ring("listening")]
        );
        assert!(a.input(Finished).contains(&Cmd::CloseSession));
    }

    #[test]
    fn finish_interrupts_speech_and_releases_focus_even_during_a_delegation() {
        let mut a = Assistant::default();
        a.input(Activate);
        a.input(Ready);
        a.input(DelegationStarted);
        a.input(AnswerAudio);
        assert_eq!(
            a.input(Finished),
            vec![
                Cmd::StopPlayback,
                Cmd::CloseSession,
                Cmd::ReleaseFocus,
                Cmd::Ring("idle")
            ]
        );
        assert_eq!(a.delegations(), 0);
        assert!(a.input(DelegationDone).is_empty());
        assert!(a.input(AnswerAudio).is_empty());
        assert_eq!(a.state, State::Idle);
        assert!(a.input(Activate).contains(&Cmd::OpenSession));
    }

    #[test]
    fn mute_and_errors_end_the_conversation() {
        let mut a = Assistant::default();
        a.input(Activate);
        assert!(a.input(MicMuted(true)).contains(&Cmd::ReleaseFocus));
        assert!(a.input(Activate).is_empty());
        a.input(MicMuted(false));
        a.input(Activate);
        assert!(a.input(Closed(true)).contains(&Cmd::Ring("error")));
        assert_eq!(a.state, State::Idle);
    }
}
