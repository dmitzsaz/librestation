//! Attach forecast pictures to the assistant's outgoing speech. Control messages
//! and PCM travel independently. Align each answer at its first voiced packet,
//! then switch pictures when that packet reaches the player, even under buffering.

mod screen;
#[cfg(test)]
mod tests;
mod text;

use std::collections::VecDeque;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Scene {
    Temperature(i8),
    Cloud,
    PartlyCloudy,
    Sun,
    Rain,
    Snow,
    Thunder,
    Fog,
    Wind,
}

#[derive(Default)]
pub struct Weather {
    requested: bool,
    next_plan: Option<Vec<Scene>>,
    turn: Turn,
    screen: screen::Screen,
}

#[derive(Default)]
struct Turn {
    created: bool,
    done: bool,
    first_text: Option<u64>,
    last_text: Option<u64>,
    plan: Option<Vec<Scene>>,
    words: text::Words,
    // Predicted times relative to the first voiced packet.
    pending: VecDeque<(u64, Scene)>,
    committed: Option<u64>,
    first_voice: Option<u64>,
    last_voice: Option<u64>,
    // Absolute positions in this player's sample stream.
    ready: VecDeque<(u64, Scene)>,
    visible: Option<(u64, Scene)>,
}

impl Weather {
    /// Both the user transcript and the delegation can supply context. Neither
    /// can directly put a picture on the screen.
    pub fn request(&mut self, text: &str) {
        self.requested |= text::weather_request(text);
    }

    pub fn forecast(&mut self, answer: &str, from_tool: bool) {
        // A follow-up like "and tomorrow?" can omit the word weather.
        let mut words = text::Words::default();
        words.append(answer, 0);
        words.append(".", 0);
        let scenes: Vec<_> = words.scenes(None).map(|(_, scene)| scene).collect();
        if from_tool
            || self.requested
            || (scenes.iter().any(|s| matches!(s, Scene::Temperature(_)))
                && scenes.iter().any(|s| !matches!(s, Scene::Temperature(_))))
        {
            self.requested = true;
            log::info!(
                "weather: forecast from_tool={from_tool}, {} cues",
                scenes.len()
            );
            // A second delegation can finish mid-word in the spoken answer.
            // Its plan belongs to a later turn. Only turn boundaries reset timing.
            self.next_plan = Some(scenes);
        }
    }

    pub fn clear_turn(&mut self) {
        self.turn = Turn::default();
        self.screen.clear();
    }

    pub fn created(&mut self) {
        if self.turn.created || self.turn.done {
            self.clear_turn();
        }
        self.turn.created = true;
    }

    pub fn done(&mut self) {
        self.turn.done = true;
    }

    pub fn fragment(&mut self, start_ms: u64, end_ms: u64, part: &str) {
        if !self.requested {
            return;
        }
        // The first fragment can precede turn.created, including on follow-ups.
        if self.turn.done {
            self.clear_turn();
        }
        let turn = &mut self.turn;
        if turn.last_text.is_some_and(|last| start_ms <= last) {
            return;
        }
        if turn.first_text.is_none() {
            turn.plan = self.next_plan.clone();
            log::info!("weather: timed transcript started");
        }
        turn.last_text = Some(start_ms);
        let first = *turn.first_text.get_or_insert(start_ms);
        // Observed 200 ms bins generally lead the spoken word. A single bin
        // after the initial anchor compensates for that lead. Never accumulate it.
        let offset = if first == start_ms {
            0
        } else {
            start_ms - first + (end_ms - start_ms).min(200)
        };
        turn.words.append(part, offset);
        // Re-evaluate unfinished words ("двадцать" → "двадцать три",
        // "дождя" → "дождя не будет"). Already queued cues stay committed.
        turn.pending = turn
            .words
            .scenes(turn.plan.as_deref())
            .filter(|(at, _)| turn.committed.is_none_or(|last| *at > last))
            .collect();
    }

    /// Called only on voiced audio, so a mark inside a pause waits for speech.
    pub fn voice(&mut self, queued_ms: u64) {
        if !self.requested {
            return;
        }
        let turn = &mut self.turn;
        let first = *turn.first_voice.get_or_insert(queued_ms);
        turn.last_voice = Some(queued_ms);
        let elapsed = queued_ms.saturating_sub(first);
        while let Some(&(offset, scene)) = turn.pending.front() {
            if offset > elapsed {
                break;
            }
            turn.pending.pop_front();
            turn.committed = Some(offset);
            if elapsed - offset < 1200 {
                turn.ready.push_back((queued_ms, scene));
            }
        }
    }

    pub fn render(&mut self, played_ms: u64) {
        if played_ms == 0 {
            return; // still buffering, or playback unavailable
        }
        match self.turn.picture(played_ms) {
            Some((scene, elapsed)) => self.screen.show(scene, elapsed),
            None => self.screen.clear(),
        }
    }
}

impl Turn {
    fn picture(&mut self, played_ms: u64) -> Option<(Scene, u64)> {
        while self.ready.front().is_some_and(|(at, _)| *at <= played_ms) {
            self.visible = self.ready.pop_front();
        }
        let (at, scene) = self.visible?;
        let elapsed = played_ms.saturating_sub(at);
        // turn.done can trail the actual speech by seconds. Do not cover the
        // clock throughout trailing silence or a long unrelated explanation.
        if played_ms.saturating_sub(self.last_voice?) >= 600 || elapsed >= 4500 {
            self.visible = None;
            return None;
        }
        Some((scene, elapsed))
    }
}
