//! Conversation state machine (pure; the daemon feeds it events and executes its commands).
//!
//! A conversation is one live session: opened on activation, kept while the user and the
//! assistant talk (the server detects turns), closed after a pause, on cancel, mic mute or
//! when the session breaks.

use serde::Serialize;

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
}

impl Assistant {
    fn end(&mut self, error: bool) -> Vec<Cmd> {
        self.state = State::Idle;
        self.pending_delegations = 0;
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
            (_, Activate) => vec![],
            (Connecting, Ready) => {
                self.state = Listening;
                vec![]
            }
            (Connecting, _) => vec![],
            // The user talks over the answer: the server stops it, drop what is buffered.
            (Speaking, UserSpeaking) => {
                let mut c = vec![Cmd::StopPlayback];
                c.extend(self.go(Listening));
                c
            }
            (_, UserSpeaking) => self.go(Listening),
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
            (Thinking, IdleTimeout) => self.go(Listening),
            _ => vec![],
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use Input::*;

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
