//! Attach forecast pictures to the assistant's outgoing speech. Control messages
//! and PCM travel independently. Align each answer at its first voiced packet,
//! then switch pictures when that packet reaches the player, even under buffering.

pub(crate) mod directed;
#[cfg(test)]
mod scenarios;
mod screen;
#[cfg(test)]
mod tests;
mod text;

use crate::hass::Readings;
use directed::Script;
use std::collections::VecDeque;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Scene {
    Temperature(i8),
    /// Signed tenths of a degree, rendered with compact digits.
    Tenths(i16),
    Humidity(u8),
    Cloud,
    PartlyCloudy,
    Sun,
    Rain,
    Snow,
    Precipitation,
    Thunder,
    Fog,
    Wind,
}

impl Scene {
    fn tenths(self) -> Option<i16> {
        match self {
            Self::Temperature(n) => Some(i16::from(n) * 10),
            Self::Tenths(n) => Some(n),
            _ => None,
        }
    }

    fn degrees(self) -> Option<i8> {
        self.tenths().map(|n| (n / 10) as i8)
    }
}

#[derive(Clone, Debug, PartialEq)]
enum Plan {
    Forecast(Vec<Scene>),
    Home(Readings),
    Directed(Script),
}

#[derive(Default)]
pub struct Weather {
    requested: bool,
    humidity_requested: bool,
    next_plan: Option<Plan>,
    turn: Turn,
    screen: screen::Screen,
}

#[derive(Default)]
struct Turn {
    created: bool,
    done: bool,
    first_text: Option<u64>,
    last_text: Option<u64>,
    plan: Option<Plan>,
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
        self.humidity_requested |= text::mentions_humidity(text);
    }

    pub fn home(&mut self, answer: &str, mut readings: Readings) {
        // A list may cover many rooms. Keep only measurements selected for
        // this answer, then wait for the voice to actually say each value.
        if !self.humidity_requested && !text::mentions_humidity(answer) {
            readings.humidity.clear();
        }
        let measurements = Plan::Home(readings);
        let mut selected = Readings::default();
        for (_, scene) in text::Words::answer(answer).scenes(Some(&measurements), false) {
            match scene {
                Scene::Humidity(percent) => selected.humidity.push(percent),
                _ => selected.temperatures.extend(scene.tenths()),
            }
        }
        let count = selected.temperatures.len() + selected.humidity.len();
        log::info!("weather: home, {count} measurements");
        self.requested |= count != 0;
        // An empty plan also blocks generic "сколько градусов" matching.
        self.next_plan = Some(Plan::Home(selected));
    }

    pub fn directed(&mut self, script: Script) {
        self.requested = true;
        self.next_plan = Some(Plan::Directed(script));
    }

    pub fn forecast(&mut self, answer: &str, from_tool: bool) {
        // A follow-up like "and tomorrow?" can omit the word weather.
        let scenes: Vec<_> = text::Words::answer(answer)
            .scenes(None, self.humidity_requested)
            .map(|(_, scene)| scene)
            .collect();
        if from_tool
            || self.requested
            || (self.humidity_requested && scenes.iter().any(|s| matches!(s, Scene::Humidity(_))))
            || (scenes.iter().any(|s| s.degrees().is_some())
                && (scenes.iter().any(|s| s.degrees().is_none()) || text::weather_request(answer)))
        {
            self.requested = true;
            log::info!(
                "weather: forecast from_tool={from_tool}, {} cues",
                scenes.len()
            );
            // A second delegation can finish mid-word in the spoken answer.
            // Its plan belongs to a later turn. Only turn boundaries reset timing.
            self.next_plan = Some(Plan::Forecast(scenes));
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
        let mut earliest = 0;
        // Keep full precision inside the legacy parser until the complete
        // number is known. Only room sensors display fractional degrees.
        let indoor = matches!(
            &turn.plan,
            Some(Plan::Home(_) | Plan::Directed(Script { home: Some(_), .. }))
        );
        let parsed = turn
            .words
            .scenes(turn.plan.as_ref(), false)
            .filter_map(|(at, scene)| {
                let scene = match scene {
                    Scene::Tenths(n) if !indoor => {
                        Scene::Temperature(directed::whole_degrees(f64::from(n) / 10.0)?)
                    }
                    _ => scene,
                };
                Some((at, scene))
            });
        let timeline = match &turn.plan {
            Some(Plan::Directed(script)) => script.timeline(&turn.words, parsed),
            _ => parsed.collect(),
        };
        turn.pending = timeline
            .into_iter()
            // A fragment such as "ясно, п" starts two cues. Give them
            // distinct positions so the committed icon cannot eat the next
            // word, and leave time for the transition to finish.
            .map(|(at, scene)| {
                let at = at.max(earliest);
                earliest = at.saturating_add(360);
                (at, scene)
            })
            .filter(|(at, _)| turn.committed.is_none_or(|last| *at > last))
            .collect();
        // The text completing a word may trail the last voiced packet. A cue
        // already due on that packet must not wait for speech that never comes.
        turn.queue_due();
    }

    /// Called only on voiced audio, so a mark inside a pause waits for speech.
    pub fn voice(&mut self, queued_ms: u64) {
        if !self.requested {
            return;
        }
        let turn = &mut self.turn;
        turn.first_voice.get_or_insert(queued_ms);
        turn.last_voice = Some(queued_ms);
        turn.queue_due();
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
    fn queue_due(&mut self) {
        let (Some(first), Some(last)) = (self.first_voice, self.last_voice) else {
            return;
        };
        let elapsed = last.saturating_sub(first);
        while let Some(&(offset, scene)) = self.pending.front() {
            if offset > elapsed {
                break;
            }
            self.pending.pop_front();
            self.committed = Some(offset);
            if elapsed - offset < 1200 {
                self.ready.push_back((last, scene));
            }
        }
    }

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
