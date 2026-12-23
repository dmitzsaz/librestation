//! Media wire types and utilities shared by players and the coordinator.
pub mod artwork;
use serde::{Deserialize, Serialize};
use serde_json::Value;

/// Parameterized player controls carried by `media.command`.
pub const TRANSPORT: &[&str] = &["seek", "restart", "shuffle", "repeat"];

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PlayState {
    #[default]
    Idle,
    Stopped,
    Paused,
    Buffering,
    Playing,
}

impl PlayState {
    pub fn is_playing(self) -> bool {
        matches!(self, PlayState::Playing | PlayState::Buffering)
    }
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Metadata {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub artist: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub album: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub art_url: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub duration_ms: Option<u64>,
}

pub fn normalized(s: &str) -> String {
    s.split(|c: char| !c.is_alphanumeric())
        .filter(|s| !s.is_empty())
        .collect::<Vec<_>>()
        .join(" ")
        .to_lowercase()
        .replace('ё', "е")
}

/// A second comparison key for Russian voice queries against Latin tags.
/// Keep the original spelling for display, provider requests and literal search.
pub fn latin_key(normalized: &str) -> String {
    const RU: &str = "абвгдежзийклмнопрстуфхцчшщъыьэюя";
    const LATIN: [&str; 32] = [
        "a", "b", "v", "g", "d", "e", "zh", "z", "i", "y", "k", "l", "m", "n", "o", "p", "r", "s",
        "t", "u", "f", "h", "ts", "ch", "sh", "sch", "", "y", "", "e", "yu", "ya",
    ];
    let mut key = String::new();
    for c in normalized.chars() {
        if let Some(i) = RU.chars().position(|v| v == c) {
            key.push_str(LATIN[i]);
        } else {
            key.push(c);
        }
    }
    key.replace('x', "ks")
        .replace("ca", "ka")
        .replace("co", "ko")
        .replace("cu", "ku")
}

pub fn item_matches(v: &Value, query: &str) -> bool {
    let title = v["title"]
        .as_str()
        .or_else(|| v["name"].as_str())
        .unwrap_or("");
    title_matches(v, title, query)
}

/// Some catalogs append the featured artist to a track's title. Only
/// remove a final credit, preserving the version and the full lead artist.
pub fn matches_without_guest(v: &Value, query: &str) -> bool {
    if v["kind"] != "track" {
        return false;
    }
    let title = v["title"].as_str().unwrap_or("").trim_end();
    let Some((base, credit)) = title
        .strip_suffix(')')
        .and_then(|s| s.rsplit_once('('))
        .or_else(|| title.strip_suffix(']').and_then(|s| s.rsplit_once('[')))
    else {
        return false;
    };
    let Some((tag, guest)) = credit.trim().split_once(char::is_whitespace) else {
        return false;
    };
    let tag = tag.strip_suffix('.').unwrap_or(tag);
    matches!(
        tag.to_ascii_lowercase().as_str(),
        "feat" | "ft" | "featuring"
    ) && !guest.trim().is_empty()
        && !guest.contains(['(', ')', '[', ']'])
        && title_matches(v, base, query)
}

fn title_matches(v: &Value, title: &str, query: &str) -> bool {
    let query = normalized(query);
    if query.is_empty() {
        return false;
    }
    let latin = latin_key(&query);
    let matches =
        |s: &str| s == query || ((!s.is_ascii() || !query.is_ascii()) && latin_key(s) == latin);
    let title = normalized(title);
    if title.is_empty() {
        return false;
    }
    if matches(&title) {
        return true;
    }
    // Compare whole artist names. A word from a different performer's
    // name plus a swapped title is not a match for the requested song.
    v["artists"].as_array().into_iter().flatten().any(|a| {
        let name = normalized(a["name"].as_str().unwrap_or(""));
        matches(&format!("{name} {title}")) || matches(&format!("{title} {name}"))
    })
}
