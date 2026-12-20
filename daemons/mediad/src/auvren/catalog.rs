//! Auvren exposes a snapshot, not a search endpoint. Keep only the fields used
//! for track lookup and playback. Refresh on demand with the server's ETag.

use super::{error, Answer, File, Queue};
use crate::music::{latin_key, normalized};
use serde::Deserialize;
use serde_json::{json, Value};
use std::collections::BTreeMap;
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
    track: Option<String>,
    disc: Option<String>,
    date: Option<String>,
}

struct Song {
    reference: String,
    title: String,
    artist: String,
    album: String,
    duration_ms: Option<u64>,
    file: File,
    album_artist: String,
    album_ref: Option<String>,
    order: (u32, u32),
    year: Option<u16>,
    search: SearchKey,
}

struct Album {
    reference: String,
    tracks: Vec<usize>,
    search: SearchKey,
}

struct SearchKey {
    key: String,
    latin: String,
    title_key: String,
}

impl SearchKey {
    fn new(title: &str, artist: &str, album: &str) -> Self {
        let key = normalized(&format!("{title} {artist} {album}"));
        Self {
            latin: latin_key(&key),
            key,
            title_key: normalized(title),
        }
    }
}

fn number(tag: Option<&str>) -> Option<u32> {
    tag?.split('/').next()?.trim().parse().ok()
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
            .or_else(|| tags.album_artist.clone())
            .unwrap_or_default();
        let album_artist = tags
            .album_artist
            .filter(nonempty)
            .unwrap_or_else(|| artist.clone());
        let album = tags.album.unwrap_or_default();
        let track_number = number(tags.track.as_deref()).or_else(|| {
            let name = std::path::Path::new(&a.path).file_name()?.to_str()?;
            name.split(|c: char| !c.is_ascii_digit())
                .next()?
                .parse()
                .ok()
        });
        Some(Self {
            reference: format!("auvren:track:{}", a.sha256),
            search: SearchKey::new(&title, &artist, &album),
            order: (
                number(tags.disc.as_deref()).unwrap_or(1),
                track_number.unwrap_or(u32::MAX),
            ),
            album_artist,
            album_ref: None,
            year: tags.date.and_then(|s| s.get(..4)?.parse().ok()),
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
            item["album"] = json!({"title":self.album,"ref":self.album_ref});
        }
        item
    }
}

#[derive(Default)]
pub(super) struct Catalog {
    songs: Vec<Song>,
    albums: Vec<Album>,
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
        self.index_albums();
        self.etag = etag;
        Ok(())
    }

    fn index_albums(&mut self) {
        let mut groups = BTreeMap::<_, Vec<usize>>::new();
        for (i, s) in self.songs.iter().enumerate() {
            if !s.album.trim().is_empty() {
                groups
                    .entry((
                        s.album_artist.trim().to_lowercase(),
                        s.album.trim().to_lowercase(),
                    ))
                    .or_default()
                    .push(i);
            }
        }
        self.albums.clear();
        for mut tracks in groups.into_values() {
            // Auvren lists paths lexicographically (1, 10, 2). Tags such as
            // "2/16" and "1/2" are authoritative within a release.
            tracks.sort_by_key(|&i| self.songs[i].order);
            let first = &self.songs[tracks[0]];
            let reference = first
                .reference
                .replacen("auvren:track:", "auvren:album:", 1);
            let search = SearchKey::new(&first.album, &first.album_artist, "");
            for &i in &tracks {
                self.songs[i].album_ref = Some(reference.clone());
            }
            self.albums.push(Album {
                reference,
                tracks,
                search,
            });
        }
    }

    fn album_item(&self, index: usize) -> Value {
        let album = &self.albums[index];
        let first = &self.songs[album.tracks[0]];
        let mut item = json!({"ref":album.reference,"kind":"album","type":"album",
            "title":first.album,"display":first.album,"artists":[],"available":true,
            "tracks_count":album.tracks.len()});
        if !first.album_artist.is_empty() {
            item["artists"] = json!([{"name":first.album_artist}]);
            item["display"] = json!(format!("{} — {}", first.album, first.album_artist));
        }
        if let Some(year) = first.year {
            item["year"] = json!(year);
        }
        if let Some(duration) = album
            .tracks
            .iter()
            .try_fold(0u64, |sum, &i| sum.checked_add(self.songs[i].duration_ms?))
        {
            item["duration_ms"] = json!(duration);
        }
        item
    }

    fn list(&self, p: &Value) -> Result<Answer, Value> {
        if p["what"].as_str().is_some_and(|s| s != "tracks") {
            return Err(error("not_supported", "Auvren lists album tracks"));
        }
        let album = self
            .albums
            .iter()
            .find(|a| a.reference == p["ref"])
            .ok_or_else(|| error("not_found", "album not found on Auvren"))?;
        let (offset, limit) = pagination(p, 20, 100)?;
        let mut page = page(&album.tracks, offset, limit, |i| self.songs[i].item());
        page["ref"] = json!(album.reference);
        page["what"] = json!("tracks");
        Ok(Answer::Data(page))
    }

    pub fn answer(&self, method: &str, p: &Value) -> Result<Answer, Value> {
        let bad = |msg| error("bad_params", msg);
        if method == "list" {
            return self.list(p);
        }
        let types = p
            .get("types")
            .map(|v| v.as_array().ok_or_else(|| bad("types must be an array")))
            .transpose()?;
        let wants = |kind: &str| {
            types.is_none_or(|t| t.is_empty() || t.iter().any(|k| k == kind))
                && p["kind"].as_str().is_none_or(|k| k == "any" || k == kind)
        };
        if !wants("track") && !wants("album") {
            return Err(error("not_supported", "Auvren supports tracks and albums"));
        }
        let mut query = p["query"].as_str().unwrap_or("").trim();
        let (mut tracks, mut albums) = (Vec::new(), Vec::new());
        if let Some(reference) = p["ref"].as_str() {
            if let Some(i) = self.songs.iter().position(|s| s.reference == reference) {
                tracks.push(i);
            } else if let Some(i) = self.albums.iter().position(|a| a.reference == reference) {
                albums.push(i);
            }
        } else {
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
                if wants("track") {
                    tracks = matches(q, self.songs.iter().map(|s| &s.search));
                }
                if wants("album") {
                    albums = matches(q, self.albums.iter().map(|a| &a.search));
                }
                if !tracks.is_empty() || !albums.is_empty() {
                    query = q.trim();
                    break;
                }
            }
        }
        // A track may only match because its album name is in its search key.
        let track = tracks.first().map(|&i| self.songs[i].item());
        let album = albums.first().map(|&i| self.album_item(i));
        let prefer_album = album
            .as_ref()
            .is_some_and(|a| crate::music::item_matches(a, query))
            && !track
                .as_ref()
                .is_some_and(|t| crate::music::item_matches(t, query));
        let hit = if prefer_album { album } else { track.or(album) };
        if method == "search" {
            let (offset, limit) = pagination(p, 5, 50)?;
            let mut result = json!({"query":query,"top_hit":hit});
            if wants("track") {
                result["tracks"] = page(&tracks, offset, limit, |i| self.songs[i].item());
            }
            if wants("album") {
                result["albums"] = page(&albums, offset, limit, |i| self.album_item(i));
            }
            return Ok(Answer::Data(result));
        }
        let context = hit.ok_or_else(|| error("not_found", "music not found on Auvren"))?;
        if method == "get" {
            return Ok(Answer::Data(context));
        }
        if p["shuffle"] == true
            || p["repeat"].as_str().is_some_and(|s| s != "off")
            || p["then"].as_str().is_some_and(|s| s != "stop")
            || p["start"]["position_ms"].as_u64().unwrap_or(0) != 0
        {
            return Err(error(
                "not_supported",
                "Auvren plays tracks in order from the beginning",
            ));
        }
        let (order, alternatives): (&[usize], Vec<Value>) = if context["kind"] == "album" {
            (
                &self.albums[albums[0]].tracks,
                albums
                    .iter()
                    .skip(1)
                    .take(3)
                    .map(|&i| self.album_item(i))
                    .collect(),
            )
        } else {
            (
                &tracks[..1],
                tracks
                    .iter()
                    .skip(1)
                    .take(3)
                    .map(|&i| self.songs[i].item())
                    .collect(),
            )
        };
        let start = &p["start"];
        let index = if start.is_null() {
            0
        } else if let Some(reference) = start["ref"].as_str() {
            order
                .iter()
                .position(|&i| self.songs[i].reference == reference)
                .ok_or_else(|| error("not_found", "track not in album"))?
        } else {
            start["index"]
                .as_u64()
                .and_then(|i| usize::try_from(i).ok())
                .filter(|&i| i < order.len())
                .ok_or_else(|| bad("invalid start index"))?
        };
        let tracks = order
            .iter()
            .map(|&i| (self.songs[i].file.clone(), self.songs[i].item()))
            .collect();
        let queue = Queue {
            context,
            tracks,
            index,
        };
        let result = json!({"context":queue.context,"now":queue.tracks[index].1,"length":order.len(),
            "shuffle":false,"repeat":"off","then":"stop","alternatives":alternatives,"skipped":0});
        Ok(Answer::Play(queue, result))
    }
}

fn pagination(p: &Value, default: usize, max: usize) -> Result<(usize, usize), Value> {
    let number = |name, default| {
        p.get(name).map_or(Ok(default), |v| {
            v.as_u64()
                .and_then(|n| usize::try_from(n).ok())
                .ok_or_else(|| error("bad_params", "invalid pagination"))
        })
    };
    let limit = number("limit", default)?;
    if !(1..=max).contains(&limit) {
        return Err(error("bad_params", format!("limit must be 1..{max}")));
    }
    Ok((number("offset", 0)?, limit))
}

fn page(hits: &[usize], offset: usize, limit: usize, item: impl Fn(usize) -> Value) -> Value {
    let items: Vec<_> = hits
        .iter()
        .copied()
        .skip(offset)
        .take(limit)
        .map(item)
        .collect();
    let next = offset + items.len();
    json!({"items":items, "total":hits.len(), "offset":offset, "next_offset":(next<hits.len()).then_some(next)})
}

fn matches<'a>(query: &str, keys: impl Iterator<Item = &'a SearchKey>) -> Vec<usize> {
    let q = normalized(query);
    if q.is_empty() {
        return vec![];
    }
    let words: Vec<_> = q.split_whitespace().collect();
    let latin = latin_key(&q);
    let mut hits = Vec::new();
    for (i, s) in keys.enumerate() {
        let literal = words.iter().all(|w| s.key.contains(w));
        if !literal
            && ((q.is_ascii() && s.key.is_ascii())
                || latin.trim().is_empty()
                || !latin.split_whitespace().all(|w| s.latin.contains(w)))
        {
            continue;
        }
        let score = (
            literal,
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
        );
        hits.push((i, score));
    }
    hits.sort_by_key(|(_, score)| std::cmp::Reverse(*score));
    hits.into_iter().map(|(i, _)| i).collect()
}
