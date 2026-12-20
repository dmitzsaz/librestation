//! Auvren exposes a snapshot, not a search endpoint. Keep only the fields used
//! for track lookup and playback. Refresh on demand with the server's ETag.

use super::{error, Answer, File};
use crate::music::{latin_key, normalized};
use serde::Deserialize;
use serde_json::{json, Value};
use std::io::BufReader;
use std::time::Duration;
use ureq::http::HeaderValue;

#[derive(Deserialize)]
struct Library {
    tracks: Vec<Track>,
}

#[derive(Deserialize)]
struct Track {
    audio: Audio,
    #[serde(default)]
    metadata: Metadata,
}

#[derive(Deserialize)]
struct Audio {
    path: String,
    url: String,
    sha256: String,
    size: u64,
}

#[derive(Default, Deserialize)]
struct Metadata {
    duration_ms: Option<u64>,
    tags: Option<Tags>,
}

#[derive(Default, Deserialize)]
struct Tags {
    title: Option<String>,
    artist: Option<String>,
    album_artist: Option<String>,
    album: Option<String>,
}

struct Song {
    reference: String,
    title: String,
    artist: String,
    album: String,
    duration_ms: Option<u64>,
    file: File,
    key: String,
    latin: String,
    title_key: String,
}

impl Song {
    fn new(base: &str, track: Track) -> Option<Self> {
        let a = track.audio;
        // Never accept a URL supplied by an IPC caller, or follow a catalog
        // entry to another host. Auvren has already percent-encoded this path.
        let path = a.url.strip_prefix("/v1/files/")?;
        if path.is_empty() || path.contains(['?', '#']) || a.sha256.is_empty() || a.size == 0 {
            return None;
        }
        let tags = track.metadata.tags.unwrap_or_default();
        let nonempty = |s: &String| !s.trim().is_empty();
        let title = tags.title.filter(nonempty).unwrap_or_else(|| {
            std::path::Path::new(&a.path)
                .file_stem()
                .unwrap_or_default()
                .to_string_lossy()
                .into_owned()
        });
        let artist = tags
            .artist
            .filter(nonempty)
            .or(tags.album_artist)
            .unwrap_or_default();
        let album = tags.album.unwrap_or_default();
        let key = normalized(&format!("{title} {artist} {album}"));
        Some(Self {
            reference: format!("auvren:track:{}", a.sha256),
            latin: latin_key(&key),
            key,
            title_key: normalized(&title),
            title,
            artist,
            album,
            duration_ms: track.metadata.duration_ms,
            file: File {
                url: format!("{base}{}", a.url),
                size: a.size,
            },
        })
    }

    fn item(&self) -> Value {
        let display = if self.artist.is_empty() {
            self.title.clone()
        } else {
            format!("{} — {}", self.title, self.artist)
        };
        let mut item = json!({"ref":self.reference,"kind":"track","title":self.title,
            "display":display,"artists":[],"available":true,"duration_ms":self.duration_ms});
        if !self.artist.is_empty() {
            item["artists"] = json!([{"name":self.artist}]);
        }
        if !self.album.is_empty() {
            item["album"] = json!({"title":self.album});
        }
        item
    }
}

#[derive(Default)]
pub(super) struct Catalog {
    songs: Vec<Song>,
    etag: Option<HeaderValue>,
}

impl Catalog {
    pub fn refresh(
        &mut self,
        agent: &ureq::Agent,
        base: &str,
        timeout: Duration,
    ) -> Result<(), Value> {
        let mut request = agent
            .get(format!("{base}/v1/library"))
            .config()
            .timeout_global(Some(timeout))
            .build();
        if let Some(tag) = &self.etag {
            request = request.header("If-None-Match", tag);
        }
        let response = request.call().map_err(|e| {
            let reason = if matches!(e, ureq::Error::Timeout(_)) {
                "timeout"
            } else {
                "network"
            };
            error(reason, format!("Auvren library: {e}"))
        })?;
        match response.status().as_u16() {
            304 if self.etag.is_some() => return Ok(()),
            200 => {}
            status => {
                let reason = match status {
                    503 => "provider_unavailable",
                    429 => "rate_limited",
                    401 | 403 => "auth_required",
                    _ => "provider_error",
                };
                let mut e = error(reason, format!("Auvren library: HTTP {status}"));
                if let Some(secs) = response
                    .headers()
                    .get("retry-after")
                    .and_then(|v| v.to_str().ok()?.parse::<u64>().ok())
                {
                    e["retry_after_ms"] = json!(secs.saturating_mul(1000));
                }
                return Err(e);
            }
        }
        let etag = response.headers().get("etag").cloned();
        let body = response
            .into_body()
            .into_with_config()
            .limit(64 * 1024 * 1024)
            .reader();
        let library: Library = serde_json::from_reader(BufReader::new(body)).map_err(|e| {
            error(
                if e.is_io() {
                    "network"
                } else {
                    "provider_error"
                },
                format!("Auvren library: {e}"),
            )
        })?;
        self.songs = library
            .tracks
            .into_iter()
            .filter_map(|t| Song::new(base, t))
            .collect();
        self.etag = etag;
        Ok(())
    }

    fn matches(&self, query: &str) -> Vec<&Song> {
        let q = normalized(query);
        if q.is_empty() {
            return vec![];
        }
        let words: Vec<_> = q.split_whitespace().collect();
        let mut hits: Vec<_> = self
            .songs
            .iter()
            .filter(|s| words.iter().all(|w| s.key.contains(w)))
            .collect();
        if hits.is_empty() {
            let latin = latin_key(&q);
            if !latin.trim().is_empty() {
                hits.extend(self.songs.iter().filter(|s| {
                    (!q.is_ascii() || !s.key.is_ascii())
                        && latin.split_whitespace().all(|w| s.latin.contains(w))
                }));
            }
        }
        // Prefer a title to an incidental album or artist match. Retain the
        // snapshot's stable order among equal scores, including across pages.
        hits.sort_by_key(|s| {
            std::cmp::Reverse((
                s.title_key == q,
                s.title_key.starts_with(&q),
                s.title_key.contains(&q),
                words
                    .iter()
                    .filter(|w| s.title_key.split_whitespace().any(|t| t == **w))
                    .count(),
                words
                    .iter()
                    .filter(|w| s.key.split_whitespace().any(|t| t == **w))
                    .count(),
            ))
        });
        hits
    }

    pub fn answer(&self, method: &str, p: &Value) -> Result<Answer, Value> {
        let bad = |msg| error("bad_params", msg);
        if let Some(types) = p.get("types") {
            let types = types
                .as_array()
                .ok_or_else(|| bad("types must be an array"))?;
            if !types.is_empty() && !types.iter().any(|t| t == "track") {
                return Err(error("not_supported", "Auvren only searches tracks"));
            }
        }
        if method == "play"
            && (!matches!(p["kind"].as_str(), None | Some("track" | "any"))
                || p["shuffle"] == true
                || p["repeat"].as_str().is_some_and(|s| s != "off")
                || p["then"].as_str().is_some_and(|s| s != "stop")
                || !p["start"].is_null())
        {
            return Err(error(
                "not_supported",
                "Auvren plays one track from the start",
            ));
        }
        let mut query = p["query"].as_str().unwrap_or("").trim();
        let hits = if let Some(reference) = p["ref"].as_str() {
            self.songs
                .iter()
                .find(|s| s.reference == reference)
                .into_iter()
                .collect()
        } else {
            let mut hits = vec![];
            for q in std::iter::once(query).chain(
                p["alt_queries"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter_map(Value::as_str)
                    .take(5),
            ) {
                if q.chars().count() > 200 {
                    return Err(bad("query is longer than 200 characters"));
                }
                hits = self.matches(q);
                if !hits.is_empty() {
                    query = q.trim();
                    break;
                }
            }
            hits
        };
        if method == "search" {
            let number = |name, default| {
                p.get(name).map_or(Ok(default), |v| {
                    v.as_u64()
                        .and_then(|n| usize::try_from(n).ok())
                        .ok_or_else(|| bad("invalid pagination"))
                })
            };
            let limit = number("limit", 5)?;
            let offset = number("offset", 0)?;
            if !(1..=50).contains(&limit) {
                return Err(bad("limit must be 1..50"));
            }
            let items: Vec<_> = hits
                .iter()
                .skip(offset)
                .take(limit)
                .map(|s| s.item())
                .collect();
            let next = offset + items.len();
            return Ok(Answer::Data(
                json!({"query":query,"top_hit":hits.first().map(|s| s.item()),
                "tracks":{"items":items, "total":hits.len(), "offset":offset,
                    "next_offset":(next < hits.len()).then_some(next)}}),
            ));
        }
        let song = hits
            .first()
            .ok_or_else(|| error("not_found", "track not found on Auvren"))?;
        let item = song.item();
        if method == "get" {
            return Ok(Answer::Data(item));
        }
        let alternatives: Vec<_> = hits.iter().skip(1).take(3).map(|s| s.item()).collect();
        Ok(Answer::Play(
            song.file.clone(),
            json!({"context":item, "now":item, "length":1,
            "shuffle":false,"repeat":"off","then":"stop","alternatives":alternatives,"skipped":0}),
        ))
    }
}
