//! Music by its name, and the buttons of the player. The active player and
//! the features that a service has are authoritative. Never turn a request for
//! certain music into any other one.
use super::{
    action::Action,
    api::Intent::{self, *},
};
use crate::thinker::{station_tool, DeviceCall};
use serde_json::{json, Value};
use std::sync::{
    atomic::{AtomicBool, Ordering::Relaxed},
    mpsc, Arc,
};
use std::time::{Duration, Instant};

/// What is named, how it was heard, and the names to choose from. Returns the
/// one the user meant.
pub(super) type Choose = Arc<dyn Fn(&'static str, &str, &[String]) -> Option<usize> + Send + Sync>;

#[derive(Debug, PartialEq)]
pub(super) enum Request {
    Transport(&'static str, Value),
    /// Whether to like the current song, or to take the like back.
    Favorite(bool),
    /// The favorite songs of the user.
    Library,
    Title(Title),
}

/// Music named aloud, so the spelling is only a hint.
#[derive(Debug, PartialEq)]
pub(super) struct Title {
    pub intent: Intent,
    pub kind: &'static str,
    pub query: String,
    /// Right after the current song, not at the end of the queue.
    pub next: bool,
    /// Queued behind the music that the same request starts.
    pub after: bool,
    /// Out of the "album" or by the "artist" that is playing now.
    pub from: Option<&'static str>,
    /// The album or the artist that the user named together with the song.
    pub of: Option<String>,
    /// Whatever this artist has released last. The query is the artist.
    pub newest: bool,
}

pub(super) struct Plan {
    tool: &'static str,
    args: Value,
    /// The player, and the song if the command is about it. They must be the
    /// same when the command is carried out.
    current: Option<(String, Option<Value>)>,
}

/// The player that the buttons control, whatever its state.
pub(super) fn current(status: &Value) -> Option<&Value> {
    let mut players = status["players"].as_array()?.iter();
    players.find(|p| p["id"] == status["active"])
}

fn active(status: &Value) -> Option<&Value> {
    let on = |p: &&Value| {
        let state = p["state"].as_str();
        matches!(state, Some("playing" | "paused" | "buffering"))
    };
    current(status).filter(on)
}

/// The service of this player, or the default one, if it can do that.
fn provider<'a>(all: &'a Value, player: Option<&Value>, feature: &str) -> Option<&'a Value> {
    all["providers"].as_array()?.iter().find(|p| {
        p["available"] == true
            && player.map_or(p["name"] == all["default"], |id| p["player"] == *id)
            && supports(p, feature)
    })
}

fn supports(p: &Value, feature: &str) -> bool {
    p["features"]
        .as_array()
        .is_some_and(|fs| fs.iter().any(|f| f == feature))
}

fn display(item: &Value) -> Option<String> {
    let s = item["display"]
        .as_str()
        .or_else(|| item["title"].as_str())
        .or_else(|| item["name"].as_str())?
        .trim();
    (!s.is_empty() && !s.chars().any(char::is_control) && s.chars().count() <= 160)
        .then(|| s.to_owned())
}

fn listing(items: &[Value]) -> Option<String> {
    if items.is_empty() {
        return Some("Список пуст.".into());
    }
    Some(
        items
            .iter()
            .take(4)
            .map(display)
            .collect::<Option<Vec<_>>>()?
            .join(", "),
    )
}

fn idle() -> Action {
    Action::Reply("no_playback", "Сейчас ничего не играет.".into())
}

pub(super) fn inspect(i: Intent, device: &DeviceCall) -> Option<Action> {
    let call = |name, a| station_tool(device, name, &a)?.ok();
    let text = match i {
        Now | Queue => {
            let status = call("music_now", Value::Null)?;
            if !matches!(
                status["state"].as_str(),
                Some("playing" | "paused" | "buffering")
            ) {
                return Some(idle());
            }
            if i == Now {
                let state = match status["state"].as_str()? {
                    "paused" => "На паузе",
                    "buffering" => "Загружается",
                    _ => "Сейчас играет",
                };
                format!("{state} {}.", display(&status["item"])?)
            } else {
                let queue = call("music_queue", json!({"before":0,"after":3}))?;
                let items = queue["items"].as_array()?;
                if items.is_empty() {
                    return Some(Action::Reply("empty_queue", "Очередь пуста.".into()));
                }
                if !status["item"]["ref"].is_string() || items[0]["ref"] != status["item"]["ref"] {
                    return None;
                }
                if items.len() == 1 && queue["partial"] == true {
                    return None;
                }
                if items.len() == 1 {
                    "Дальше в очереди нет треков.".into()
                } else {
                    format!("Дальше в очереди — {}.", listing(&items[1..])?)
                }
            }
        }
        Services => {
            let all = call("music_providers", Value::Null)?;
            let services = all["providers"]
                .as_array()?
                .iter()
                .filter(|p| p["available"] == true)
                .filter_map(|p| p["name"].as_str())
                .collect::<Vec<_>>();
            if services.is_empty() {
                "Нет доступных музыкальных сервисов.".into()
            } else {
                format!("Доступны {}.", services.join(", "))
            }
        }
        _ => return None,
    };
    Some(Action::Reply("live_answer", text))
}

impl Title {
    pub fn new(
        intent: Intent,
        kind: &'static str,
        query: String,
        from: Option<&'static str>,
        of: Option<String>,
    ) -> Self {
        Self {
            intent,
            kind,
            query,
            next: false,
            after: false,
            from,
            of,
            newest: false,
        }
    }

    /// A second piece of music in one request must not replace the first.
    pub fn queue(&mut self) {
        self.intent = Enqueue;
        self.next = false;
        self.after = true;
    }

    /// Another title for the song asked for before, so by the same artist.
    pub fn renamed(&mut self, earlier: Option<String>) {
        if self.from.is_some() {
            return;
        }
        let of = self.of.take().filter(|of| *of != self.query);
        self.of = of.or(earlier);
        if self.of.is_some() && self.kind != "album" {
            self.kind = "track";
        }
    }

    fn prepare(
        &self,
        status: &Value,
        all: &Value,
        device: &DeviceCall,
        choose: &Choose,
    ) -> Option<Action> {
        let playing = active(status);
        // The queue belongs to the player that is playing.
        let queue = self.intent == Enqueue && !self.after;
        let player = match playing {
            Some(player) if queue => Some(&player["id"]),
            None if queue => return Some(idle()),
            _ => None,
        };
        let main = provider(all, player, "search")?;
        let services = all["providers"].as_array()?;
        // Music that one service lacks may be in another one, such as the
        // home library. Its results come last.
        let others = services
            .iter()
            .filter(|o| self.intent == NamedPlay && o["name"] != main["name"])
            .filter(|o| o["available"] == true && supports(o, "search"))
            .map(|o| o["name"].clone())
            .collect();
        let catalog = Catalog {
            device: device.clone(),
            choose: choose.clone(),
            main: main["name"].clone(),
            others,
            listened: status["listened"].as_array().cloned().unwrap_or_default(),
        };
        let mut album = None;
        let hit = if self.newest {
            catalog.newest(self, &status["item"])?
        } else if self.kind == "playlist" || self.intent == Search {
            let found = catalog.search(&self.query, &catalog.main, &[self.kind], 5)?;
            let items = found[format!("{}s", self.kind)]["items"].as_array()?;
            if self.intent == Search {
                return Some(Action::Reply("search_result", listing(items)?));
            }
            // Search ranks by relevance. The reply names what plays.
            let mut items = items.iter().filter(|v| usable(v, self.kind));
            let exact = items.clone().find(|v| named(v, &self.query));
            exact.or_else(|| items.next())?.clone()
        } else {
            let now = &status["item"];
            let mut found = Found::Nothing;
            if self.from == Some("album") {
                album = Some(now["album"]["ref"].as_str()?);
                let songs = catalog.list(album?, "tracks")?;
                found = catalog.one_of(&self.query, "track", &songs).into();
            }
            if matches!(found, Found::Nothing) {
                // What plays may be a single of the same artist.
                album = None;
                found = catalog.find(self, now)?;
            }
            match found {
                Found::Music(hit) => hit,
                Found::OnlyPlaces(places) => return self.unknown(&places),
                Found::Nothing => return None,
            }
        };
        let reference = hit["ref"].as_str()?;
        let owner = service(&hit)?;
        let owner = services.iter().find(|o| o["name"] == owner)?;
        let plan = match self.intent {
            NamedPlay if supports(owner, "play") => Plan {
                tool: "music_play",
                args: match album {
                    // The rest of the album follows its song.
                    Some(album) => json!({"ref":album,"start":{"ref":reference},"takeover":true}),
                    None => json!({"ref":reference,"takeover":true}),
                },
                current: None,
            },
            Enqueue if supports(owner, "enqueue") => Plan {
                tool: "music_enqueue",
                args: json!({"ref":reference,"at":if self.next {"next"} else {"end"}}),
                // The song may end meanwhile. That changes nothing.
                current: match player {
                    Some(id) => Some((id.as_str()?.to_owned(), None)),
                    None => None,
                },
            },
            _ => return None,
        };
        Some(Action::Playback(plan))
    }

    /// Better to ask at once than to guess or to search for long.
    fn unknown(&self, places: &[Value]) -> Option<Action> {
        let (what, how) = match self.kind {
            "album" => ("такой альбом", "он"),
            _ => ("такую песню", "она"),
        };
        let mut names = places.iter().map(|v| (display(v), v["kind"] == "album"));
        let place = match (names.next()?, names.next()) {
            ((Some(name), true), None) => format!(" на альбоме {name}"),
            ((Some(name), false), None) => format!(" у {name}"),
            // Several fit the name, so do not pretend to know which.
            _ => String::new(),
        };
        let text = format!("Не удалось найти {what}{place}. Как {how} называется?");
        Some(Action::Ask("unknown_title", text))
    }
}

impl Request {
    /// `choose` tells which music in the catalog the user named.
    pub fn prepare(&self, device: &DeviceCall, choose: &Choose) -> Option<Action> {
        let status = device("mediad", "media.status", Value::Null).ok()?;
        let all = device("mediad", "music.providers", Value::Null).ok()?;
        let playing = active(&status);
        let song = &status["item"]["ref"];
        let plan = |tool, player: &Value, args| {
            let current = Some((player["id"].as_str()?.to_owned(), Some(song.clone())));
            Some(Action::Playback(Plan {
                tool,
                args,
                current,
            }))
        };
        match self {
            Self::Title(title) => title.prepare(&status, &all, device, choose),
            Self::Transport(cmd, params) => {
                let Some(player) = playing else {
                    return Some(idle());
                };
                if !player["caps"].as_array()?.iter().any(|v| v == cmd)
                    && provider(&all, Some(&player["id"]), cmd).is_none()
                {
                    return Some(Action::Reply(
                        "unsupported_player",
                        "У этого плеера нет такой функции.".into(),
                    ));
                }
                let mut args = params.clone();
                args["cmd"] = json!(cmd);
                args["player"] = player["id"].clone();
                plan("media", player, args)
            }
            Self::Favorite(on) => {
                let Some(player) = playing else {
                    return Some(idle());
                };
                let owner = provider(&all, Some(&player["id"]), "like")?;
                if owner["name"] != service(&status["item"])? {
                    return None;
                }
                plan("music_like", player, json!({"ref":song,"on":on}))
            }
            Self::Library => {
                let owner = provider(&all, None, "play")?;
                let songs = &owner["library"]["favorite_tracks"];
                Some(Action::Playback(Plan {
                    tool: "music_play",
                    args: json!({"ref":songs.as_str()?,"takeover":true}),
                    current: None,
                }))
            }
        }
    }
}

/// What the search for a name has come to.
enum Found {
    Music(Value),
    /// The artist or the album is known, but it has no such song.
    OnlyPlaces(Vec<Value>),
    Nothing,
}

impl From<Option<Value>> for Found {
    fn from(hit: Option<Value>) -> Self {
        hit.map_or(Self::Nothing, Self::Music)
    }
}

/// How long to wait for the other services once the main one has answered. A
/// sleeping disk must not hold up the others.
const OTHERS: Duration = Duration::from_millis(400);
/// The same for the songs of several albums and artists.
const LISTS: Duration = Duration::from_millis(1500);

/// Runs `work` for all of these at once. A late answer is dropped.
fn spread<I: Send + 'static, T: Send + 'static>(
    items: impl IntoIterator<Item = I>,
    work: impl Fn(I) -> Option<T> + Clone + Send + 'static,
) -> mpsc::Receiver<(usize, Option<T>)> {
    let (send, answers) = mpsc::channel();
    for (i, item) in items.into_iter().enumerate() {
        let (send, work) = (send.clone(), work.clone());
        std::thread::spawn(move || {
            let _ = send.send((i, work(item)));
        });
    }
    answers
}

/// What has come in time. Always in the same order, whoever answers first.
fn gather<T>(answers: &mpsc::Receiver<(usize, Option<T>)>, wait: Duration) -> Vec<T> {
    let until = Instant::now() + wait;
    let left = || until.saturating_duration_since(Instant::now());
    let mut all: Vec<_> = std::iter::from_fn(|| answers.recv_timeout(left()).ok()).collect();
    all.sort_by_key(|(i, _)| *i);
    all.into_iter().filter_map(|(_, answer)| answer).collect()
}

/// The music of all services, as one request sees it.
#[derive(Clone)]
struct Catalog {
    device: DeviceCall,
    choose: Choose,
    main: Value,
    others: Vec<Value>,
    /// The artists that were listened to here, the latest first.
    listened: Vec<Value>,
}

impl Catalog {
    fn call(&self, tool: &str, args: &Value) -> Option<Value> {
        station_tool(&self.device, tool, args)?
            .inspect_err(|e| log::warn!("decisions: {tool}: {e}"))
            .ok()
    }

    fn search(&self, query: &str, service: &Value, types: &[&str], limit: u8) -> Option<Value> {
        let args = json!({"query":query,"provider":service,"types":types,"limit":limit});
        self.call("music_search", &args)
    }

    fn everywhere(&self, query: &str) -> Option<Value> {
        const TYPES: &[&str] = &["artist", "album", "track"];
        let (catalog, words) = (self.clone(), query.to_owned());
        let others = spread(self.others.clone(), move |name| {
            catalog.search(&words, &name, TYPES, 15)
        });
        let found = self.search(query, &self.main, TYPES, 15);
        found
            .into_iter()
            .chain(gather(&others, OTHERS))
            .reduce(|found, more| joined(found, &more))
    }

    /// All of these searches at once, in the same order.
    fn searches(&self, queries: &[String]) -> Vec<Option<Value>> {
        std::thread::scope(|scope| {
            let running: Vec<_> = queries
                .iter()
                .map(|query| scope.spawn(|| self.everywhere(query)))
                .collect();
            running.into_iter().map(|q| q.join().ok()?).collect()
        })
    }

    fn list(&self, of: &str, what: &str) -> Option<Vec<Value>> {
        let args = match what {
            "albums" | "singles" => json!({"ref":of,"what":what,"limit":100}),
            _ => json!({"ref":of,"limit":100}),
        };
        match self.call("music_list", &args)?["items"].take() {
            Value::Array(items) => Some(items),
            _ => None,
        }
    }

    /// The songs or the albums that this album or artist has.
    fn parts(&self, place: &Value, part: &str) -> Option<Vec<Value>> {
        match (part, place["kind"] == "album") {
            ("album", true) => Some(vec![place.clone()]),
            ("album", false) => self.list(place["ref"].as_str()?, "albums"),
            _ => self.list(place["ref"].as_str()?, "tracks"),
        }
    }

    /// The last release: an album, or a single as well if any music will do.
    fn newest(&self, wanted: &Title, now: &Value) -> Option<Value> {
        let artist = match wanted.from {
            Some(_) => now["artists"][0].clone(),
            None => self.artist(&wanted.query)?,
        };
        let artist = artist["ref"].as_str()?;
        let kinds: &[&str] = match wanted.kind {
            "album" => &["albums"],
            _ => &["singles", "albums"],
        };
        // Each list begins with the latest one.
        let lists = std::thread::scope(|scope| {
            let running: Vec<_> = kinds
                .iter()
                .map(|kind| scope.spawn(|| self.list(artist, kind)))
                .collect();
            running
                .into_iter()
                .map(|list| list.join().ok()?)
                .collect::<Option<Vec<_>>>()
        })?;
        let mut last = lists
            .into_iter()
            .filter_map(|list| list.into_iter().find(|v| usable(v, "album")));
        let first = last.next()?;
        let Some(second) = last.next() else {
            return Some(first);
        };
        let later = |a: &Value, b: &Value| match a["year"].as_u64().cmp(&b["year"].as_u64()) {
            std::cmp::Ordering::Equal => self.released(a) >= self.released(b),
            order => order.is_gt(),
        };
        Some(if later(&first, &second) {
            first
        } else {
            second
        })
    }

    /// The full date, such as 2026-12-25. The lists have only the year.
    fn released(&self, album: &Value) -> Option<String> {
        let details = (self.device)("mediad", "music.get", json!({"ref":album["ref"]})).ok()?;
        Some(details["release_date"].as_str()?.to_owned())
    }

    /// The artist with this name, however it is spelled.
    fn artist(&self, heard: &str) -> Option<Value> {
        if let Some(artist) = self.familiar(heard) {
            return Some(artist);
        }
        let mut queries = vec![heard.to_owned()];
        queries.extend(latin(heard));
        let found = self.searches(&queries);
        let mut all: Vec<_> = found.iter().flatten().flat_map(credited).collect();
        let mut seen = std::collections::HashSet::new();
        all.retain(|(_, a)| seen.insert(a["ref"].to_string()));
        if let Some((_, artist)) = all.iter().find(|(_, v)| named(v, heard)) {
            return Some(artist.clone());
        }
        if let Some(artist) = self.listened_to(heard, 1) {
            return Some(artist);
        }
        let names: Vec<_> = all.iter().map(|(name, _)| name.clone()).collect();
        let picked = (!names.is_empty()).then(|| (self.choose)("artist", heard, &names))?;
        log::info!("decisions: artist={picked:?} candidates={}", names.len());
        Some(all.swap_remove(picked?).1)
    }

    /// The artist that was listened to here and sounds the same. That is a
    /// better guess than a stranger whose name is spelled closer: "Мэтт Кид" is
    /// madk1d, not Matt Kidd.
    fn familiar(&self, heard: &str) -> Option<Value> {
        self.listened_to(heard, 0)
    }

    /// `most` is how many consonants may be misheard: "Маккида" is still madk1d.
    fn listened_to(&self, heard: &str, most: usize) -> Option<Value> {
        let sound = sound(heard)?;
        let artist = self.listened.iter().find(|a| {
            let known = called(a).and_then(self::sound);
            known.is_some_and(|known| alike(&known, &sound, most))
        })?;
        log::info!("decisions: familiar artist misheard<={most}");
        let mut artist = artist.clone();
        if !artist["ref"].is_string() {
            // Music from a phone comes with the bare names of its artists.
            let name = called(&artist)?;
            let found = self.search(name, &self.main, &["artist"], 5)?;
            let mut same = found["artists"]["items"].as_array()?.iter();
            artist = same.find(|v| named(v, name))?.clone();
        }
        artist["kind"] = json!("artist");
        Some(artist)
    }

    /// None if the catalog has nothing at all to choose from.
    fn find(&self, wanted: &Title, now: &Value) -> Option<Found> {
        let title = &wanted.query;
        let whose = match wanted.from {
            Some(_) => Some(now["artists"][0]["name"].as_str()?.to_owned()),
            None => wanted.of.clone(),
        };
        let heard = match &whose {
            // Otherwise a namesake by somebody else is an exact match.
            Some(of) if !normalize(title).contains(&normalize(of)) => format!("{title} {of}"),
            _ => title.clone(),
        };
        let kind = wanted.kind;
        let fits = |v: &Value| kind == "any" || v["kind"] == kind;
        // "Включи Пинк Флойд" names nothing but the artist.
        let whose = whose.filter(|of| kind != "artist" && normalize(of) != normalize(title));
        let Some(of) = whose else {
            let (hit, _) = self.by_ear([&heard, title], kind, now)?;
            return Some(hit.map(|(hit, _)| hit).into());
        };
        // What to look for in the place that the user named.
        let part = if kind == "album" { "album" } else { "track" };
        let done = Arc::new(AtomicBool::new(false));
        let mut inside = {
            let words = (heard.clone(), of.clone());
            let (catalog, done) = (self.clone(), done.clone());
            spread([words], move |(heard, of)| {
                catalog.inside(&heard, &of, part, &done)
            })
            .into_iter()
        };
        let (hit, rows) = self.by_ear([&heard, title], kind, now).unwrap_or_default();
        let hit = match hit.filter(|(v, _)| fits(v)) {
            Some((hit, true)) => {
                done.store(true, Relaxed);
                return Some(Found::Music(hit));
            }
            hit => hit.map(|(hit, _)| hit),
        };
        let Some((places, song)) = inside.next().and_then(|(_, answer)| answer) else {
            return Some(hit.into());
        };
        // A home library has no artists to look into, and its songs are not
        // in the lists of the others.
        let theirs = |v: &Value| places.iter().any(|p| belongs(v, p) || credited_to(v, p));
        let named_so = |v: &Value| usable(v, part) && named(v, title);
        let song = match song {
            Some(song) if named(&song, title) => Some(song),
            other => {
                let same = rows.iter().find(|v| named_so(v) && theirs(v));
                same.cloned().or(other)
            }
        };
        // The same title by somebody else is a different song.
        let hit = hit.filter(|v| {
            // The catalog has both "Аквариум" and "Aquarium".
            places.iter().any(|place| belongs(v, place))
                || (song.is_none()
                    && places.iter().all(|place| v["ref"] != place["ref"])
                    && credits(v, &of))
        });
        let hit = if kind == "any" {
            hit.or(song)
        } else {
            song.or(hit)
        };
        Some(match hit {
            Some(hit) => Found::Music(hit),
            None => Found::OnlyPlaces(places),
        })
    }

    /// Speech recognition writes foreign names as they sound, and it is easy
    /// to take a song for an artist, so look among all of them.
    fn by_ear(
        &self,
        [heard, title]: [&str; 2],
        kind: &'static str,
        now: &Value,
    ) -> Option<(Option<Hit>, Vec<Value>)> {
        let latin = latin(heard);
        let mut queries = vec![heard.to_owned()];
        queries.extend(latin.clone());
        queries.extend((title != heard).then(|| title.to_owned()));
        let mut results = self.searches(&queries).into_iter();
        let found = results.next()??;
        // A foreign name in Russian letters can match a namesake of another
        // kind: there is a song called "Пинк Флойд".
        let kinds: &[&'static str] = match latin {
            Some(_) if kind == "any" => &["artist"],
            Some(_) => &[kind],
            None => &[kind, "artist", "track", "album"],
        };
        let items = |kind: &'static str| {
            let items = found[format!("{kind}s")]["items"].as_array();
            items.into_iter().flatten().filter(move |v| usable(v, kind))
        };
        // Namesakes are listed by popularity, but the user may well be going
        // through the songs of one artist.
        let playing = &now["artists"][0];
        let near = |v: &&Value| {
            playing["ref"].is_string() && (belongs(v, playing) || v["ref"] == playing["ref"])
        };
        let exact = kinds
            .iter()
            .flat_map(|kind| items(kind))
            .find(|v| named(v, heard) && near(v));
        let exact = exact.or_else(|| {
            kinds.iter().find_map(|kind| {
                items(kind).find(|v| named(v, heard)).or_else(|| {
                    let said = items(kind).filter_map(|v| Some((said(v, heard, title)?, v)));
                    // The first one of the longest.
                    said.reduce(|best, v| if v.0 > best.0 { v } else { best })
                        .map(|(_, v)| v)
                })
            })
        });
        if let Some(hit) = exact {
            log::info!("decisions: exact kind={}", hit["kind"]);
            return Some((Some((hit.clone(), true)), Vec::new()));
        }
        if matches!(kind, "artist" | "any") {
            let most = usize::from(kind == "artist");
            if let Some(artist) = self.listened_to(heard, most) {
                return Some((Some((artist, true)), Vec::new()));
            }
        }
        let mut all: Vec<(String, Value)> = Vec::new();
        for (name, item) in std::iter::once(found)
            .chain(results.flatten())
            .flat_map(|found| candidates(&found))
        {
            if !all.iter().any(|(n, _)| *n == name) {
                all.push((name, item));
            }
        }
        let (names, rows): (Vec<_>, Vec<_>) = all.into_iter().unzip();
        if names.is_empty() {
            return None;
        }
        let picked = (self.choose)("song, album or artist", heard, &names);
        log::info!("decisions: music={picked:?} candidates={}", names.len());
        let hit = picked.and_then(|i| Some((rows.get(i)?.clone(), false)));
        Some((hit, rows))
    }

    /// Speech recognition loses short titles: "Surreal" becomes "Sorry", and
    /// the catalog finds nothing. Among the songs of the named album or artist
    /// the title is still easy to tell. Returns where it has looked, too.
    fn inside(
        &self,
        heard: &str,
        of: &str,
        part: &'static str,
        done: &AtomicBool,
    ) -> Option<(Vec<Value>, Option<Value>)> {
        let mut queries = vec![of.to_owned()];
        queries.extend(latin(of));
        let mut all: Vec<(String, Value)> = Vec::new();
        for (name, item) in self
            .searches(&queries)
            .iter()
            .flatten()
            .flat_map(candidates)
        {
            let known = |(n, v): &(String, Value)| *n == name && service(v) == service(&item);
            if item["kind"] != "track" && !all.iter().any(known) {
                all.push((name, item));
            }
        }
        if done.load(Relaxed) {
            return None;
        }
        // "Iceman" is an artist and several albums. Look into each of them.
        let near = |album: bool, most: usize| {
            let mut near: Vec<_> = all
                .iter()
                .map(|(_, v)| v)
                .filter(|v| (v["kind"] == "album") == album)
                .filter_map(|v| Some((distance(called(v)?, of)?, v)))
                .collect();
            // Equally close ones stay in the order of the catalog.
            near.sort_by_key(|(distance, _)| *distance);
            let mut taken = std::collections::HashMap::new();
            near.retain(|(_, v)| {
                let taken = taken.entry(service(v)).or_insert(0);
                *taken += 1;
                *taken <= most
            });
            near.into_iter().map(|(_, v)| v.clone())
        };
        // A song of an album needs no more than its few namesakes.
        let albums = if part == "album" { 0 } else { 3 };
        let near: Vec<_> = near(true, albums).chain(near(false, 2)).collect();
        log::info!("decisions: places={} of {}", near.len(), all.len());
        let catalog = self.clone();
        let list = move |place: Value| {
            let found = catalog.parts(&place, part);
            if found.is_none() {
                log::info!("decisions: no list of {}", place["kind"]);
            }
            found
        };
        let lists = spread(near.clone(), list.clone());
        // "Дрейк" is Drake, though the catalog has a Dreik as well.
        let mut names = near.iter().filter_map(called);
        let literal = names.any(|name| normalize(name) == normalize(of));
        let choose = || {
            let names: Vec<_> = all.iter().map(|(name, _)| name.clone()).collect();
            let picked = (self.choose)("album or artist", of, &names)?;
            Some(all.get(picked)?.1.clone())
        };
        let picked = self
            .familiar(of)
            .or_else(|| (!literal && !all.is_empty()).then(choose).flatten())
            .filter(|place| !near.iter().any(|p| p["ref"] == place["ref"]));
        // The place that the model has picked comes first.
        let first = picked.clone().and_then(list);
        let found = first.into_iter().chain(gather(&lists, LISTS)).flatten();
        let mut songs: Vec<Value> = Vec::new();
        for song in found.filter(|v| usable(v, part)) {
            if songs.len() < 200 && !songs.iter().any(|s| display(s) == display(&song)) {
                songs.push(song);
            }
        }
        let places: Vec<_> = picked.into_iter().chain(near).collect();
        if places.is_empty() || done.load(Relaxed) {
            return None;
        }
        let song = self.one_of(heard, part, &songs);
        Some((places, song))
    }

    /// One of these songs or albums. Nothing else may play instead of it.
    fn one_of(&self, heard: &str, kind: &str, all: &[Value]) -> Option<Value> {
        let songs = all.iter().filter(|v| usable(v, kind));
        if let Some(song) = songs.clone().find(|v| named(v, heard)) {
            return Some(song.clone());
        }
        let (songs, names): (Vec<_>, Vec<_>) = songs.filter_map(|v| Some((v, display(v)?))).unzip();
        if names.is_empty() {
            return None;
        }
        let picked = (self.choose)(if kind == "album" { ALBUM } else { SONG }, heard, &names);
        log::info!("decisions: song={picked:?} candidates={}", names.len());
        songs.get(picked?).map(|v| (*v).clone())
    }
}

/// Found music, and whether its name is exactly what was said.
type Hit = (Value, bool);

/// The name alone, without the artist.
fn called(item: &Value) -> Option<&str> {
    item["title"].as_str().or_else(|| item["name"].as_str())
}

fn usable(item: &Value, kind: &str) -> bool {
    item["kind"] == kind && item["available"] != false
}

/// The words are exactly this title, with or without its only artist.
fn named(item: &Value, words: &str) -> bool {
    let words = normalize(words);
    let normalize = |s: &str| {
        let s = normalize(s);
        // Nobody says the guests: "SURREAL (feat. SAILORR)".
        s.split(" (feat. ").next().unwrap_or(&s).to_owned()
    };
    let artist_first = item["artists"]
        .as_array()
        .and_then(|artists| match artists.as_slice() {
            [artist] => Some(format!(
                "{} {}",
                artist["name"].as_str()?,
                item["title"].as_str()?
            )),
            _ => None,
        });
    ["title", "name", "display"]
        .iter()
        .filter_map(|k| item[*k].as_str())
        .chain(artist_first.as_deref())
        .any(|s| normalize(s) == words)
}

/// How many words the title has, if the user said all of them and the artist,
/// and nothing else in the title: "Спокойная ночь" is not "Ночь".
fn said(item: &Value, heard: &str, asked: &str) -> Option<usize> {
    let words = |s: &str| -> Vec<String> {
        normalize(s)
            .split(|c: char| !c.is_alphanumeric())
            .filter(|w| !w.is_empty())
            .map(str::to_owned)
            .collect()
    };
    // Each word counts once: "Drive The Cars" is not "Cars" by The Cars.
    let without = |mut heard: Vec<String>, name: &Value| {
        let name = words(name.as_str()?);
        for word in &name {
            heard.remove(heard.iter().position(|w| w == word)?);
        }
        (!name.is_empty()).then_some((heard, name.len()))
    };
    let (rest, title) = without(words(heard), &item["title"])?;
    let known = words(item["title"].as_str()?);
    let whole = |artist: &Value| {
        let artist = words(artist.as_str().unwrap_or_default());
        words(asked)
            .iter()
            .all(|w| known.contains(w) || artist.contains(w))
    };
    item["artists"]
        .as_array()?
        .iter()
        .any(|artist| {
            // Words left over name something else, such as the album.
            without(rest.clone(), &artist["name"]).is_some_and(|(rest, _)| rest.is_empty())
                && whole(&artist["name"])
        })
        .then_some(title)
}

/// The rows of both answers of the catalog.
fn joined(mut found: Value, more: &Value) -> Value {
    for kind in ["artists", "albums", "tracks"] {
        let Some(more) = more[kind]["items"].as_array() else {
            continue;
        };
        match found[kind]["items"].as_array_mut() {
            Some(rows) => rows.extend(more.iter().cloned()),
            None => found[kind] = json!({ "items": more }),
        }
    }
    found
}

/// A song or an album of this artist, or a song of this album. The artist
/// alone is not what was asked for when a title was named too.
fn belongs(item: &Value, place: &Value) -> bool {
    let place = &place["ref"];
    item["album"]["ref"] == *place
        || item["artists"]
            .as_array()
            .is_some_and(|all| all.iter().any(|a| a["ref"] == *place))
}

/// The same by the names alone: the services do not share their refs.
fn credited_to(item: &Value, place: &Value) -> bool {
    let same = |name: &Value, place: &Value| {
        let pair = name.as_str().zip(place.as_str());
        pair.is_some_and(|(a, b)| normalize(a) == normalize(b))
    };
    if place["kind"] == "album" {
        return same(&item["album"]["title"], &place["title"]);
    }
    let mut artists = item["artists"].as_array().into_iter().flatten();
    artists.any(|a| same(&a["name"], &place["name"]))
}

/// Who has this item: "tidal" for "tidal:track:1".
fn service(item: &Value) -> Option<&str> {
    Some(item["ref"].as_str()?.split_once(':')?.0)
}

/// In how many letters two spellings of a name differ, such as "Аквариум" and
/// "Aquarium". None for different names.
fn distance(a: &str, b: &str) -> Option<usize> {
    let plain = |s: &str| -> Vec<char> {
        let s = normalize(s);
        latin(&s).unwrap_or(s).chars().collect()
    };
    let (a, b) = (plain(a), plain(b));
    Some(edits(&a, &b)).filter(|d| *d <= a.len().max(b.len()) / 3)
}

/// Edit distance, one row at a time.
fn edits(a: &[char], b: &[char]) -> usize {
    let mut row: Vec<usize> = (0..=b.len()).collect();
    for (i, x) in a.iter().enumerate() {
        let mut corner = std::mem::replace(&mut row[0], i + 1);
        for (j, y) in b.iter().enumerate() {
            let next = (corner + usize::from(x != y)).min(row[j].min(row[j + 1]) + 1);
            corner = std::mem::replace(&mut row[j + 1], next);
        }
    }
    row[b.len()]
}

/// Did the user name an artist of this very item?
fn credits(item: &Value, of: &str) -> bool {
    item["artists"].as_array().into_iter().flatten().any(|a| {
        a["name"]
            .as_str()
            .is_some_and(|name| distance(name, of).is_some())
    })
}

/// Everything the search has found, named the way the user would.
fn candidates(found: &Value) -> Vec<(String, Value)> {
    let mut all: Vec<_> = credited(found)
        .into_iter()
        .map(|(name, artist)| (format!("artist {name}"), artist))
        .collect();
    for (rows, kind, title) in [("albums", "album", "album"), ("tracks", "track", "song")] {
        for item in found[rows]["items"].as_array().into_iter().flatten() {
            let Some(name) = display(item).filter(|_| usable(item, kind)) else {
                continue;
            };
            let name = format!("{title} {name}");
            // The same recording is often listed several times. Two services
            // can have different songs under the same album title.
            let known = |(n, v): &(String, Value)| *n == name && service(v) == service(item);
            if item["ref"].is_string() && !all.iter().any(known) {
                all.push((name, item.clone()));
            }
        }
    }
    all
}

/// Russian letters written in Latin ones. None if there are none. The catalog
/// does not always see through them: "сико мод" finds nothing useful, "siko mod"
/// finds SICKO MODE.
fn latin(s: &str) -> Option<String> {
    let mut found = false;
    let mut out = String::with_capacity(s.len());
    for c in s.to_lowercase().chars() {
        let written = match c {
            'а' => "a",
            'б' => "b",
            'в' => "v",
            'г' => "g",
            'д' => "d",
            'е' | 'э' => "e",
            'ё' => "yo",
            'ж' => "zh",
            'з' => "z",
            'и' | 'й' => "i",
            'к' => "k",
            'л' => "l",
            'м' => "m",
            'н' => "n",
            'о' => "o",
            'п' => "p",
            'р' => "r",
            'с' => "s",
            'т' => "t",
            'у' => "u",
            'ф' => "f",
            'х' => "h",
            'ц' => "ts",
            'ч' => "ch",
            'ш' | 'щ' => "sh",
            'ы' => "y",
            'ю' => "yu",
            'я' => "ya",
            'ъ' | 'ь' => "",
            _ => {
                out.push(c);
                continue;
            }
        };
        found = true;
        out.push_str(written);
    }
    found.then_some(out)
}

/// What is left of a name when it is said aloud and heard by somebody who does
/// not know it: the consonants, without their voice. None if that is too little
/// to tell names apart.
fn sound(name: &str) -> Option<String> {
    let name = latin(name).unwrap_or_else(|| name.to_lowercase());
    let name = [
        ("sh", "ш"),
        ("ch", "ч"),
        ("zh", "ш"),
        ("ts", "ц"),
        ("ph", "f"),
        ("th", "t"),
        ("x", "ks"),
    ]
    .iter()
    .fold(name, |name, (from, to)| name.replace(from, to));
    let mut out = String::new();
    for c in name.chars() {
        let c = match c {
            'b' => 'p',
            'd' | '7' => 't',
            'g' | 'c' | 'q' => 'k',
            'v' | 'w' => 'f',
            'z' | '$' | '5' => 's',
            'a' | 'e' | 'i' | 'o' | 'u' | 'y' | 'h' | '0' | '1' | '3' | '4' => continue,
            c if c.is_alphanumeric() => c,
            _ => continue,
        };
        if !out.ends_with(c) {
            out.push(c);
        }
    }
    (out.chars().count() >= 3).then_some(out)
}

/// Is this the `known` sound, up to `most` misheard consonants? A short one
/// has too little left to compare then.
fn alike(known: &str, heard: &str, most: usize) -> bool {
    let (known, heard): (Vec<_>, Vec<_>) = (known.chars().collect(), heard.chars().collect());
    known == heard || known.len() >= 4 && edits(&known, &heard) <= most
}

/// The catalog may know a name only in its original spelling. A search for
/// "Пинк Флойд" finds no artist, but it does find the albums of Pink Floyd.
fn credited(found: &Value) -> Vec<(String, Value)> {
    let rows = |kind: &str| found[kind]["items"].as_array().into_iter().flatten();
    let credits = rows("albums")
        .chain(rows("tracks"))
        .flat_map(|row| row["artists"].as_array().into_iter().flatten());
    let mut artists: Vec<(String, Value)> = Vec::new();
    for artist in rows("artists")
        .filter(|a| a["available"] != false)
        .chain(credits)
    {
        if let (Some(name), Some(_)) = (display(artist), artist["ref"].as_str()) {
            if !artists.iter().any(|(_, a)| a["ref"] == artist["ref"]) {
                artists.push((name, artist.clone()));
            }
        }
    }
    artists
}

/// Asked about the songs or the albums of one known artist.
const SONG: &str = "song";
const ALBUM: &str = "album";
/// Asked about a reply of the thinker.
pub(super) const REFUSAL: &str = "refusal";

/// Which of these did the user name, if any?
pub(super) fn question(text: &str, what: &str, names: &[String]) -> Value {
    let none = match what {
        REFUSAL => "There is no such refusal",
        _ => "None of these was named, or it is a different title",
    };
    let choices: Vec<_> = names
        .iter()
        .enumerate()
        .map(|(i, name)| json!({"value":i.to_string(),"description":name}))
        .chain([json!({"value":"none","description":none})])
        .collect();
    let instructions = if what == REFUSAL {
        "A music speaker replied to its user. The speaker has the whole music catalog. Does the reply refuse to play music that the user wants to hear: it cannot be played, there is no access, a library has to be connected? Choose none if music was started, if the reply asks which song is meant, or if it is about anything else.".to_owned()
    } else if matches!(what, SONG | ALBUM) {
        format!("The words in question are the title of one of these {what}s. The artist or the album is right, but speech recognition can write the title in Russian letters as it sounds, translate it or slightly mishear it. Read the words and the titles aloud, taking digits, symbols and abbreviations as any words they can stand for: which title is it? Do not pick the nearest one if the words as a whole sound different: then choose none.")
    } else {
        format!("The request comes from speech recognition. Which {what} does the user name with the given words? A foreign name may be written in Russian letters as it sounds, translated, or slightly misheard.")
    };
    json!({"input":text,"questions":[{
        "name":"name","type":"choice",
        "instructions":instructions,
        "choices":choices
    }]})
}

/// Names are compared in this form.
fn normalize(s: &str) -> String {
    s.to_lowercase()
        .replace('ё', "е")
        .replace(" — ", " ")
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

impl Plan {
    /// Which service has the music.
    pub fn music(&self) -> String {
        self.args.to_string()
    }

    pub fn service(&self) -> Option<&str> {
        service(&self.args)
    }

    pub fn execute(self, device: &DeviceCall) -> Option<String> {
        if let Some((id, song)) = self.current {
            let status = device("mediad", "media.status", Value::Null).ok()?;
            if active(&status).is_none()
                || status["active"] != id
                || song.is_some_and(|song| status["item"]["ref"] != song)
            {
                return Some("Воспроизведение изменилось. Повторите запрос.".into());
            }
        }
        let v = station_tool(device, self.tool, &self.args)?.ok()?;
        Some(match self.tool {
            "music_like" if v["ref"] == self.args["ref"] && v["on"] == self.args["on"] => {
                if v["on"] == true {
                    "Трек добавлен в избранное."
                } else {
                    "Трек удалён из избранного."
                }
                .into()
            }
            "music_play" => format!("Включаю {}.", display(&v["now"])?),
            "music_enqueue" if v["added"].as_u64()? > 0 => "Музыка добавлена в очередь.".into(),
            "media" => "Плеер принял команду.".into(),
            _ => return None,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::{alike, distance, sound};

    #[test]
    fn a_name_nobody_knows_is_heard_as_another_one() {
        for (heard, name) in [
            ("Мэтт Кида", "madk1d"),
            ("Дона Таливера", "Don Toliver"),
            ("Трэвис Скотт", "Travis Scott"),
        ] {
            assert_eq!(sound(heard), sound(name), "{heard}");
        }
        for (heard, name) in [
            ("Дрейка", "Don Toliver"),
            ("Дона Омара", "Don Toliver"),
            ("Трэвиса Баркера", "Travis Scott"),
            ("Мэтта Деймона", "madk1d"),
            ("Мадонну", "madk1d"),
        ] {
            assert_ne!(sound(heard), sound(name), "{heard}");
        }
        assert_eq!(sound("Кино"), None);
        let nearly = |heard, name| alike(&sound(name).unwrap(), &sound(heard).unwrap(), 1);
        assert!(nearly("Маккида", "madk1d"));
        for heard in ["Мадонну", "Макана", "Металлику", "Мэтта Деймона"]
        {
            assert!(!nearly(heard, "madk1d"), "{heard}");
        }
    }

    #[test]
    fn names_are_compared_by_sound() {
        for (a, b) in [
            ("Аквариум", "Aquarium"),
            ("Дон Толивера", "Don Toliver"),
            ("Кино", "Кино"),
        ] {
            assert!(distance(a, b).is_some(), "{a} {b}");
        }
        for (a, b) in [
            ("Pearl", "IzRosh"),
            ("Nitrous", "Jeff Buckley"),
            ("Дон Толивера", "Kodak Black"),
        ] {
            assert!(distance(a, b).is_none(), "{a} {b}");
        }
    }
}
