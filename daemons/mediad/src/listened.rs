//! Whose music is really listened to here. What was started by mistake is
//! stopped within seconds and does not count.
use crate::coordinator::Player;
use serde_json::Value;
use std::collections::VecDeque;
use std::path::PathBuf;
use std::time::{Duration, Instant};

const ENOUGH: Duration = Duration::from_secs(30);
/// How many artists to remember.
const MOST: usize = 12;

#[derive(Default)]
pub struct Listened {
    /// The latest first.
    artists: VecDeque<Value>,
    /// What plays now, and since when.
    now: Option<(Value, Instant)>,
    /// Kept across restarts here.
    file: Option<PathBuf>,
}

impl Listened {
    pub fn load(file: Option<PathBuf>) -> Self {
        let saved = file.as_ref().and_then(|f| std::fs::read(f).ok());
        Self {
            artists: saved
                .and_then(|text| serde_json::from_slice(&text).ok())
                .unwrap_or_default(),
            now: None,
            file,
        }
    }

    fn save(&self) {
        let Some(file) = &self.file else { return };
        let text = serde_json::to_vec(&self.artists).unwrap_or_default();
        if let Err(e) = ls_ipc::write_atomic(file, &text) {
            log::warn!("listened artists: {e}");
        }
    }

    /// After every change of the players, and before the answer is read.
    pub fn observe(&mut self, active: Option<&Player>, now: Instant) {
        let item = active
            .filter(|p| p.state.is_playing() && !p.item.is_null())
            .map(|p| &p.item);
        if let Some((known, since)) = &self.now {
            if now.saturating_duration_since(*since) >= ENOUGH {
                let before = self.artists.clone();
                let artists = known["artists"].as_array().into_iter().flatten();
                for artist in artists.rev().filter(|a| a["name"].is_string()) {
                    self.artists.retain(|a| a["name"] != artist["name"]);
                    self.artists.push_front(artist.clone());
                }
                self.artists.truncate(MOST);
                if self.artists != before {
                    self.save();
                }
            }
            if item.is_some_and(|item| item["ref"] == known["ref"]) {
                return;
            }
        }
        self.now = item.map(|item| (item.clone(), now));
    }

    pub fn artists(&self) -> &VecDeque<Value> {
        &self.artists
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::coordinator::PlayState;
    use serde_json::json;

    #[test]
    fn a_mistake_that_was_stopped_at_once_is_not_remembered() {
        let dir = tempfile::tempdir().unwrap();
        let file = Some(dir.path().join("listened.json"));
        let mut heard = Listened::load(file.clone());
        let mut now = Instant::now();
        let mut play = |names: &[&str], secs| {
            let artists: Vec<_> = names.iter().map(|n| json!({"name":n})).collect();
            let player = Player {
                state: PlayState::Playing,
                item: json!({"ref":names,"artists":artists}),
                ..Default::default()
            };
            heard.observe(Some(&player), now);
            now += Duration::from_secs(secs);
            heard.observe(None, now);
            let names = heard.artists().iter();
            names
                .filter_map(|a| Some(a["name"].as_str()?.to_owned()))
                .collect::<Vec<_>>()
        };
        assert_eq!(play(&["A", "B"], 40), ["A", "B"]);
        assert_eq!(play(&["Mistake"], 8), ["A", "B"]);
        assert_eq!(play(&["B"], 30), ["B", "A"]);
        for i in 0..20 {
            play(&[&i.to_string()], 60);
        }
        assert_eq!(play(&["B"], 60).len(), MOST);
        assert_eq!(Listened::load(file).artists(), heard.artists());
    }
}
