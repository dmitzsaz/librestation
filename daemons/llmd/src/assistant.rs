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
    loud_samples: usize,
}

#[derive(Debug, PartialEq, Eq)]
pub enum Timeout {
    Idle,
    UserSilence,
    UserTurnLimit,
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
    waiting_since: Option<Instant>,
}

impl Assistant {
    fn end(&mut self, error: bool) -> Vec<Cmd> {
        self.state = State::Idle;
        self.pending_delegations = 0;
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
        if s != State::Listening {
            self.speech = None;
        }
        vec![Cmd::Ring(match s {
            State::Idle => "idle",
            State::Connecting | State::Listening => "listening",
            State::Thinking => "processing",
            State::Speaking => "speaking",
        })]
    }

    pub fn delegations(&self) -> u32 {
        self.pending_delegations
    }

    pub fn user_speaking(&self) -> bool {
        self.speech.is_some()
    }

    /// Observe the selected, gained network microphone. After two seconds of
    /// quiet, send digital silence in place of low background noise to help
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
        now.duration_since(speech.last_active) >= Duration::from_secs(2)
    }

    pub fn timeout(
        &mut self,
        now: Instant,
        playing: bool,
        typed: bool,
        idle: Duration,
        answer: Duration,
    ) -> Option<Timeout> {
        if playing || typed || self.pending_delegations != 0 {
            self.waiting_since = None;
            return None;
        }
        match self.state {
            State::Listening => {
                if let Some(speech) = &self.speech {
                    if now.duration_since(speech.last_active) >= Duration::from_secs(3) {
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

    pub fn can_announce(&self, dnd: bool) -> bool {
        self.state == State::Idle && !self.mic_muted && !dnd
    }

    pub fn input(&mut self, i: Input) -> Vec<Cmd> {
        use Input::*;
        use State::*;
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
                self.answer_done = false;
                self.pending_delegations = 0;
                vec![Cmd::AcquireFocus, Cmd::OpenSession, Cmd::Ring("listening")]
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
                self.speech.get_or_insert_with(|| {
                    let now = Instant::now();
                    UserSpeech {
                        started: now,
                        last_active: now,
                        loud_samples: 0,
                    }
                });
                c
            }
            (Listening, UserTurn) => self.go(Thinking),
            (_, AssistantSpeaking) | (_, AnswerAudio) => {
                if self.state != Speaking {
                    self.answer_done = false;
                }
                self.go(Speaking)
            }
            (_, AssistantTurn) => {
                self.answer_done = true;
                vec![]
            }
            (Speaking, PlaybackFinished) if self.answer_done => {
                self.answer_done = false;
                self.go(if self.pending_delegations > 0 {
                    Thinking
                } else {
                    Listening
                })
            }
            (_, DelegationStarted) => {
                self.pending_delegations += 1;
                if self.state == Listening {
                    return self.go(Thinking);
                }
                vec![]
            }
            (_, DelegationDone) => {
                self.pending_delegations = self.pending_delegations.saturating_sub(1);
                vec![]
            }
            (Listening, IdleTimeout) if self.pending_delegations == 0 => self.end(false),
            (Thinking | Speaking, IdleTimeout) if self.pending_delegations == 0 => {
                self.go(Listening)
            }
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
        a.timeout(
            now,
            false,
            false,
            Duration::from_secs(3),
            Duration::from_secs(20),
        )
    }

    #[test]
    fn missing_user_end_frees_focus_and_allows_next_wake() {
        let (mut a, t) = talking();
        let at = |ms| t + Duration::from_millis(ms);
        let background = [65; 512]; // -54 dBFS
        assert!(!a.quiet_mic(at(1000), &background, 16000));
        assert!(a.quiet_mic(at(2000), &background, 16000));
        // A click and a repeated start do not keep the session alive.
        assert!(!a.quiet_mic(at(2500), &[1024; 512], 16000));
        a.input(UserSpeaking);
        assert!(a.quiet_mic(at(2600), &background, 16000));
        assert_eq!(timeout(&mut a, at(2999)), None);
        assert_eq!(timeout(&mut a, at(3000)), Some(Timeout::UserSilence));
        let c = a.input(IdleTimeout);
        assert!(c.contains(&Cmd::ReleaseFocus) && c.contains(&Cmd::CloseSession));
        assert!(!a.user_speaking());
        assert!(a.input(Activate).contains(&Cmd::OpenSession));
        a.input(Ready);
        assert!(!a.quiet_mic(at(4000), &background, 16000));
        assert_eq!(timeout(&mut a, at(4000)), None);
        assert_eq!(timeout(&mut a, at(7000)), Some(Timeout::Idle));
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
            a.timeout(silent, true, false, Duration::ZERO, Duration::ZERO),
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
            vec![Cmd::AcquireFocus, Cmd::OpenSession, Cmd::Ring("listening")]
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
        assert!(a.input(IdleTimeout).iter().all(|c| *c != Cmd::CloseSession)); // still waiting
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
