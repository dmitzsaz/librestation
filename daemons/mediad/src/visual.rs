//! Translate the active player's updates into one-shot transport feedback and a
//! continuous playback flag. No renderer needs to know how a provider reports tracks.

use crate::coordinator::{PlayState, Player};
use serde_json::{json, Value};
use std::time::{Duration, Instant};

#[derive(Default)]
pub struct Visuals {
    player: String,
    playing: bool,
    // Buffering suspends the light but does not count as a pause.
    was_playing: bool,
    focus_pause: bool,
    track: Option<String>,
    history: Vec<String>,
    index: Option<u64>,
    // A skip routed by us has already displayed its clip when the adapter echoes it.
    skip: Option<(&'static str, Instant)>,
}

impl Visuals {
    pub fn snapshot(&self) -> Value {
        json!({"playing": self.playing})
    }

    /// Called only for accepted, explicitly routed commands, never for focus changes.
    pub fn command(&mut self, player: &str, cmd: &str, now: Instant) -> Option<Value> {
        if self.player != player {
            return None;
        }
        self.focus_pause = false;
        let action = match cmd {
            "next" => "next",
            "previous" => "previous",
            _ => return None,
        };
        self.skip = Some((action, now + Duration::from_secs(4)));
        Some(json!({"playing": self.playing, "action": action}))
    }

    fn track_change(&mut self, p: &Player, now: Instant) -> Option<&'static str> {
        let index = p.queue["index"].as_u64();
        let key = p.item["ref"].as_str().map(str::to_owned).or_else(|| {
            p.metadata
                .title
                .as_ref()
                .map(|t| format!("{:?}/{t}", p.metadata.artist))
        })?;
        if self.track.as_ref() == Some(&key) {
            return None;
        }
        let old_index = std::mem::replace(&mut self.index, index);
        let old = self.track.replace(key.clone())?;
        let routed = self.skip.take().filter(|(_, until)| now < *until);
        // A phone cast can omit the queue entirely. Recognise a return to the
        // preceding track, otherwise treat a different item as a forward skip.
        let back = match (routed, old_index, index) {
            (Some((direction, _)), _, _) => direction == "previous",
            (_, Some(a), Some(b)) if a != b => b < a,
            _ => self.history.last() == Some(&key),
        };
        if back {
            self.history.pop();
        } else {
            if self.history.len() == 16 {
                self.history.remove(0);
            }
            self.history.push(old);
        }
        routed
            .is_none()
            .then_some(if back { "previous" } else { "next" })
    }

    pub fn changed(&mut self, active: Option<&Player>, now: Instant) -> Option<Value> {
        let before = self.playing;
        if active.is_none_or(|p| p.id != self.player) {
            *self = Self::default();
        }
        let Some(p) = active else {
            return before.then(|| self.snapshot());
        };
        self.player.clone_from(&p.id);
        self.focus_pause |= p.paused_by_focus;
        let mut action = self.track_change(p, now).filter(|_| self.was_playing);
        self.playing = p.state == PlayState::Playing && !p.paused_by_focus;
        match p.state {
            PlayState::Playing => {
                if !self.was_playing {
                    action = Some("resume");
                }
                self.was_playing = true;
            }
            PlayState::Paused => {
                if self.was_playing {
                    action = Some("pause");
                }
                self.was_playing = false;
            }
            PlayState::Idle | PlayState::Stopped => {
                *self = Self {
                    player: p.id.clone(),
                    ..Self::default()
                };
                action = None;
            }
            PlayState::Buffering => {}
        }
        if self.focus_pause {
            action = None;
            if self.playing {
                self.focus_pause = false;
            }
        }
        (before != self.playing || action.is_some())
            .then(|| json!({"playing": self.playing, "action": action}))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::coordinator::{Coordinator, Extras, FocusMode, COMMANDS};

    fn setup() -> Coordinator {
        let mut c = Coordinator::new(0.5);
        c.register(
            1,
            "test",
            COMMANDS.iter().map(|s| s.to_string()).collect(),
            None,
            Default::default(),
        )
        .unwrap();
        c
    }

    fn update(c: &mut Coordinator, v: &mut Visuals, state: PlayState, id: &str) -> Option<Value> {
        c.update_extras(
            1,
            "test",
            Extras {
                item: Some(json!({"ref":id})),
                ..Default::default()
            },
        )
        .unwrap();
        c.update(1, "test", Some(state), None, Some(100)).unwrap();
        v.changed(c.active(), Instant::now())
    }

    #[test]
    fn phone_updates_and_routed_skips() {
        use PlayState::*;
        let (mut c, mut v) = (setup(), Visuals::default());
        assert_eq!(update(&mut c, &mut v, Buffering, "a"), None);
        assert_eq!(
            update(&mut c, &mut v, Playing, "a").unwrap()["action"],
            "resume"
        );
        assert_eq!(update(&mut c, &mut v, Playing, "a"), None);
        assert_eq!(
            update(&mut c, &mut v, Buffering, "a").unwrap()["playing"],
            false
        );
        assert_eq!(
            update(&mut c, &mut v, Playing, "a").unwrap()["action"],
            Value::Null
        );
        assert_eq!(
            update(&mut c, &mut v, Playing, "b").unwrap()["action"],
            "next"
        );
        assert_eq!(
            update(&mut c, &mut v, Playing, "a").unwrap()["action"],
            "previous"
        );
        assert_eq!(
            v.command("test", "next", Instant::now()).unwrap()["action"],
            "next"
        );
        assert_eq!(update(&mut c, &mut v, Playing, "c"), None);
        assert_eq!(
            v.command("test", "previous", Instant::now()).unwrap()["action"],
            "previous"
        );
        assert_eq!(update(&mut c, &mut v, Playing, "a"), None);
        assert_eq!(
            update(&mut c, &mut v, Paused, "a").unwrap()["action"],
            "pause"
        );
        assert_eq!(update(&mut c, &mut v, Paused, "a"), None);
        assert_eq!(
            update(&mut c, &mut v, Playing, "a").unwrap()["action"],
            "resume"
        );
        c.client_gone(1);
        assert_eq!(
            v.changed(c.active(), Instant::now()).unwrap()["playing"],
            false
        );
    }

    #[test]
    fn queue_direction_wins_over_history_and_skip_intent_expires() {
        let (mut c, mut v) = (setup(), Visuals::default());
        let mut track = |v: &mut Visuals, index: u64, id: &str| {
            c.update_extras(
                1,
                "test",
                Extras {
                    queue: Some(json!({"index":index})),
                    ..Default::default()
                },
            )
            .unwrap();
            update(&mut c, v, PlayState::Playing, id).unwrap()
        };
        track(&mut v, 3, "a");
        assert_eq!(track(&mut v, 2, "b")["action"], "previous");
        assert_eq!(v.command("other", "next", Instant::now()), None);
        v.command("test", "previous", Instant::now() - Duration::from_secs(5));
        assert_eq!(track(&mut v, 3, "a")["action"], "next");
        assert_eq!(track(&mut v, 4, "b")["action"], "next");
    }

    #[test]
    fn focus_transitions_are_silent() {
        let (mut c, mut v) = (setup(), Visuals::default());
        update(&mut c, &mut v, PlayState::Playing, "a");
        let (token, _) = c.acquire_focus(2, "speech", FocusMode::Pause);
        assert_eq!(
            v.changed(c.active(), Instant::now()).unwrap(),
            json!({"playing":false,"action":null})
        );
        assert_eq!(update(&mut c, &mut v, PlayState::Paused, "a"), None);
        c.release_focus(2, token).unwrap();
        assert_eq!(v.changed(c.active(), Instant::now()), None);
        assert_eq!(
            update(&mut c, &mut v, PlayState::Playing, "a").unwrap(),
            json!({"playing":true,"action":null})
        );
    }
}
