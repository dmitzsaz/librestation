//! The thinking side of the assistant: when GPT-Live delegates a request, a Codex model on the
//! same ChatGPT subscription (the Responses API behind the Codex CLI) answers it with tools —
//! web/page, X, Genius, Sefaria and HTTP tools, plus the station itself
//! (timers, volume, music, rear light, do-not-disturb). What it writes is
//! handed back to the voice and spoken.

use crate::auth::TokenSource;
use crate::hass;
use crate::search::Search;
use crate::session::END_SESSION;
use crate::weather::directed;
use crate::xsearch::XSearch;
use serde_json::{json, Value};
use std::io::BufRead;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

const RESPONSES_URL: &str = "https://chatgpt.com/backend-api/codex/responses";
const MAX_TOOL_ROUNDS: usize = 6;
/// Characters of answer handed back to be spoken.
const SPOKEN_MAX: usize = 1200;

/// Calls into the station's daemons by service, method and JSON parameters.
pub type DeviceCall = Arc<dyn Fn(&str, &str, Value) -> Result<Value, String> + Send + Sync>;

pub struct Thinker {
    pub agent: ureq::Agent,
    pub tokens: Arc<TokenSource>,
    pub search: Arc<Search>,
    pub x: Arc<XSearch>,
    pub research: crate::tools::Tools,
    pub device: DeviceCall,
    pub model: String,
    pub effort: String,
}

#[derive(Clone, Debug)]
pub struct Turn {
    pub user: bool,
    pub text: String,
}

pub enum Answer {
    Speak(String),
    Directed(String, directed::Script),
    /// A successful forecast lookup also identifies location-only follow-ups.
    Forecast(String),
    /// Live room measurements from this delegation only.
    Home(String, hass::Readings),
    EndSession,
}

fn spoken_answer(
    text: &str,
    cues: &Value,
    forecast: Option<&directed::Forecast>,
    home: Option<hass::Home>,
) -> Result<Answer, String> {
    let spoken: String = text.trim().chars().take(SPOKEN_MAX).collect();
    if spoken.is_empty() {
        return Err("the model returned no text".into());
    }
    let readings = home
        .filter(|_| forecast.is_none())
        .map(hass::Home::readings);
    if let Some(script) = directed::Script::parse(&spoken, cues, forecast, readings.as_ref()) {
        Ok(Answer::Directed(spoken, script))
    } else if forecast.is_some() {
        Ok(Answer::Forecast(spoken))
    } else if let Some(readings) = readings {
        Ok(Answer::Home(spoken, readings))
    } else {
        Ok(Answer::Speak(spoken))
    }
}

/// Most searches per `parallel_search` call.
const MAX_SEARCHES: usize = 10;

/// `parallel_search`: DuckDuckGo and X queries in one call, run concurrently.
fn parallel_search_tool(x_tweets: bool, x_users: bool) -> Value {
    let mut sources = vec!["duckduckgo"];
    if x_tweets {
        sources.push("x");
    }
    let mut props = json!({
        "query": { "type": "string", "minLength": 1, "description": "Focused search query; X supports exact phrases, from:user, OR, hashtags and filters." },
        "source": { "type": "string", "enum": sources, "description": "duckduckgo for web pages, x for X/Twitter." },
        "max_results": { "type": "integer", "minimum": 1, "maximum": 10, "description": "DuckDuckGo results per query; default 5." },
    });
    if x_tweets {
        props["query_type"] = json!({ "type": "string", "enum": ["Latest", "Top"], "description": "X tweet order; default Latest." });
        props["max_pages"] = json!({ "type": "integer", "minimum": 1, "maximum": 5, "description": "X pages per query (~20 tweets each); default 1." });
    }
    if x_users {
        props["search_type"] = json!({ "type": "string", "enum": ["tweets", "users"], "description": "X search target; default tweets." });
    }
    json!({
        "type": "function", "name": "parallel_search", "strict": false,
        "description": "Search DuckDuckGo (web) and X/Twitter concurrently in ONE call: pass a searches array, each entry with query and source. \
                        Up to 10 searches run at once; results come back in order, each with data or an error. Batch web and X queries together.",
        "parameters": { "type": "object", "required": ["searches"], "properties": {
            "searches": { "type": "array", "minItems": 1, "maxItems": MAX_SEARCHES,
                          "items": { "type": "object", "properties": props, "required": ["query", "source"] } } } },
    })
}

fn tools(x_tweets: bool, x_users: bool) -> Vec<Value> {
    let f = |name: &str, desc: &str, props: Value, required: &[&str]| {
        json!({ "type": "function", "name": name, "description": desc, "strict": false,
                "parameters": { "type": "object", "properties": props, "required": required } })
    };
    vec![
        parallel_search_tool(x_tweets, x_users),
        f(
            END_SESSION,
            "Immediately end this voice conversation in silence when the user asks the assistant to stop talking, stop listening or disconnect. Keep music, timers and wake word detection running. Only use for a direct request to end this interaction.",
            json!({}),
            &[],
        ),
        f(
            "timer_start",
            "Start a countdown on this speaker. Convert the full duration to seconds. The nearest timer appears on screen and rings locally.",
            json!({ "seconds": { "type": "integer", "minimum": 1, "maximum": 86400 }, "label": { "type": "string" } }),
            &["seconds"],
        ),
        f(
            "timer_list",
            "List running timers, their ids and remaining_ms, and the ringing timer. Round remaining time up to seconds.",
            json!({}),
            &[],
        ),
        f(
            "timer_cancel",
            "Cancel a running timer by id from timer_list. Only for explicit requests to cancel ALL timers, pass all=true instead of an id.",
            json!({ "id": { "type": "integer", "minimum":1 }, "all": { "type": "boolean" } }),
            &[],
        ),
        f(
            "timer_dismiss",
            "Silence the timer ringing now. Leave every running countdown alone.",
            json!({}),
            &[],
        ),
        f(
            "alarm_set",
            "Create a local clock alarm with time, or update an existing alarm by id from alarm_list. Omit unchanged fields when updating. For a one-time alarm give a date if requested; otherwise a new alarm uses the next occurrence. For a repeating alarm specify weekdays. Use enabled to turn an existing alarm off or on. An empty label clears it.",
            json!({
                "id": { "type": "integer", "minimum": 1 },
                "time": { "type": "string", "pattern": "^([01][0-9]|2[0-3]):[0-5][0-9]$", "description": "24-hour time HH:MM on this speaker, required when creating an alarm" },
                "date": { "type": "string", "description": "Specific date for a one-time alarm: today, tomorrow or YYYY-MM-DD in the speaker's time zone" },
                "weekdays": { "type": "array", "items": { "type": "string", "enum": ["mon", "tue", "wed", "thu", "fri", "sat", "sun"] }, "description": "All seven for daily, Monday through Friday for weekdays, empty to switch to a one-time alarm" },
                "label": { "type": "string" },
                "enabled": { "type": "boolean" }
            }),
            &[],
        ),
        f(
            "alarm_list",
            "Read this speaker's current local date and time and its alarms with their ids, local schedule, enabled state, next local occurrence and currently ringing ids.",
            json!({}),
            &[],
        ),
        f(
            "alarm_delete",
            "Remove a scheduled alarm by id from alarm_list.",
            json!({ "id": { "type": "integer", "minimum": 1 } }),
            &["id"],
        ),
        f(
            "alarm_dismiss",
            "Silence the alarms ringing now and keep their schedules.",
            json!({}),
            &[],
        ),
        f(
            "volume_get",
            "Current speaker volume (0-100) and mute state.",
            json!({}),
            &[],
        ),
        f(
            "volume_set",
            "Set the speaker volume in percent.",
            json!({ "level": { "type": "integer", "minimum": 0, "maximum": 100 } }),
            &["level"],
        ),
        f(
            "media",
            "Control playback on the speaker. Auvren supports play, pause, stop, next and previous. For TIDAL, \
             seek: position_ms (absolute) or delta_ms (+/- relative, e.g. -10000 = back 10 s); restart: current track from \
             the beginning (\"play it again\"); shuffle: on; repeat: mode off|all|one (\"repeat this song\" = one).",
            json!({
                "cmd": { "type": "string", "enum": ["play", "pause", "play_pause", "stop", "next", "previous", "seek", "restart", "shuffle", "repeat"] },
                "position_ms": { "type": "integer", "minimum": 0 },
                "delta_ms": { "type": "integer" },
                "on": { "type": "boolean" },
                "mode": { "type": "string", "enum": ["off", "all", "one"] },
            }),
            &["cmd"],
        ),
        f(
            "music_search",
            "Search for music. Names are searched as written: when the user said a Latin-script name in \
             Russian (\"Рэдиохэд\", \"Мьюз\"), pass the original spelling as query (\"Radiohead\") and other likely \
             spellings in alt_queries (tried in order until something is found). Returns top_hit and per-type pages of \
             items, each with ref (pass it to music_play / music_list) and display (say that). \
             For an album by a known artist, include both artist and album in the query and request type album.",
            json!({
                "provider": { "type": "string", "enum": ["tidal","auvren"], "description": "Only when the user names a service. Omit for automatic routing. Auvren searches tracks and albums." },
                "query": { "type": "string", "minLength": 1, "maxLength": 200 },
                "alt_queries": { "type": "array", "items": { "type": "string" }, "maxItems": 4 },
                "types": { "type": "array", "items": { "type": "string", "enum": ["track", "album", "artist", "playlist", "mix"] } },
                "limit": { "type": "integer", "minimum": 1, "maximum": 50, "description": "Items per type, default 5." },
            }),
            &["query"],
        ),
        f(
            "music_play",
            "Start music NOW, replacing the current queue. Use music_enqueue for requests to play something next. \
             Music the user did not name (\"put some music on\", a \
             mood, a genre) is ref tidal:favorites:tracks or one of their mixes from tidal:my:mixes, never a query. Give either ref (from a search or list; \
             or current / current:album / current:artist for what plays now) or query (+ kind; same transliteration \
             rules and alt_queries as music_search). kind any (default) takes the best hit. For an artist, mode: \
             top_tracks (default), radio (similar music), all (whole discography), latest (newest album). \
             start: {index} (0-based) or {ref} of a track inside an album/playlist. For a single numbered song, \
             find the album, use music_list to get that track, then play its ref. then: stop (default) — set radio ONLY \
             if the user asked to continue with similar music. takeover defaults to true (a phone casting gets \
             disconnected). Returns context, now (the first track), length and up to 3 alternatives — confirm briefly \
             with the display strings, mention an alternative only if the hit looks doubtful.",
            json!({
                "provider": { "type": "string", "enum": ["tidal","auvren"], "description": "Only when the user names a service. Omit for automatic routing. Auvren plays tracks and albums." },
                "ref": { "type": "string" },
                "query": { "type": "string", "maxLength": 200 },
                "alt_queries": { "type": "array", "items": { "type": "string" }, "maxItems": 4 },
                "kind": { "type": "string", "enum": ["any", "track", "album", "artist", "playlist", "mix"] },
                "mode": { "type": "string", "enum": ["top_tracks", "radio", "all", "latest"] },
                "start": { "type": "object", "properties": {
                    "index": { "type": "integer", "minimum": 0 }, "ref": { "type": "string" },
                    "position_ms": { "type": "integer", "minimum": 0 } } },
                "shuffle": { "type": "boolean" },
                "repeat": { "type": "string", "enum": ["off", "all", "one"] },
                "then": { "type": "string", "enum": ["stop", "radio"] },
                "takeover": { "type": "boolean" },
            }),
            &[],
        ),
        f(
            "music_list",
            "List the contents of a ref: album → tracks; artist → what: top_tracks (default) | albums (newest first) | \
             singles | compilations | similar | radio; playlist/mix → tracks; track → radio. The user's own library: \
             tidal:favorites:tracks|albums|artists|playlists|mixes, tidal:my:playlists, tidal:my:mixes (use these to find \
             \"my playlist X\" by name, then music_play its ref).",
            json!({
                "ref": { "type": "string" },
                "what": { "type": "string", "enum": ["tracks", "top_tracks", "albums", "singles", "compilations", "similar", "radio"] },
                "offset": { "type": "integer", "minimum": 0 },
                "limit": { "type": "integer", "minimum": 1, "maximum": 100 },
            }),
            &["ref"],
        ),
        f(
            "music_enqueue",
            "Add music to the current queue, including TIDAL Connect from a phone. Use at next for the track \
             immediately after the current one and end to append. Give a ref or query+kind as in music_play. \
             For one song by an artist use kind artist and max 1. Returns the number added.",
            json!({
                "ref": { "type": "string" },
                "query": { "type": "string", "maxLength": 200 },
                "alt_queries": { "type": "array", "items": { "type": "string" }, "maxItems": 4 },
                "kind": { "type": "string", "enum": ["any", "track", "album", "artist", "playlist", "mix"] },
                "at": { "type": "string", "enum": ["next", "end"] },
                "max": { "type": "integer", "minimum": 1, "maximum": 100, "description": "Number of tracks requested, e.g. 1 for any song by the artist." },
            }),
            &[],
        ),
        f(
            "music_queue",
            "What played before and what comes next in the speaker's queue (context, index, length, items). For \
             \"what is playing\" prefer music_now.",
            json!({ "before": { "type": "integer", "minimum": 0, "maximum": 20 }, "after": { "type": "integer", "minimum": 0, "maximum": 20 } }),
            &[],
        ),
        f(
            "music_now",
            "What plays now: source (local or a phone app), context (album/playlist/artist), item (track with ref, \
             artists, album) and queue position.",
            json!({}),
            &[],
        ),
        f(
            "music_like",
            "Add (on: true) or remove (on: false) a track/album/artist/playlist to the user's favorites; ref defaults to \
             the current track.",
            json!({ "ref": { "type": "string" }, "on": { "type": "boolean" } }),
            &["on"],
        ),
        f(
            "ring_music_get",
            "Read the music animation of the speaker's top LED ring: style, current effect, playing.",
            json!({}),
            &[],
        ),
        f(
            "ring_music_set",
            "Choose the music animation on the top LED ring (кольцо, светомузыка). Auto starts with ball, cycles ball → blink → disco → polar on track changes, reverses for previous, and keeps the effect on pause/resume. Fixed modes react to audio but keep the same effect. Off disables only music visuals on the ring.",
            json!({"style":{"type":"string","enum":["auto","ball","blink","disco","polar","off"]}}),
            &["style"],
        ),
        f(
            "ambient_get",
            "Read the speaker's rear light strip settings, do-not-disturb (dnd) and output status. Use before relative changes.",
            json!({}),
            &[],
        ),
        f(
            "ambient_set",
            "Control the speaker's own rear light strip. Specify at least one setting. Use on alone to restore or switch off. \
             Setting color, brightness or effect powers it on unless on is false. Use static for a solid color. \
             Rainbow generates its own colors. Other effects use the chosen color.",
            json!({
                "on": { "type": "boolean" },
                "color": { "type": "array", "minItems": 4, "maxItems": 4,
                           "items": { "type": "integer", "minimum": 0, "maximum": 255 },
                           "description": "[red, green, blue, white]. Normally set white to 0. Stock violet is [107,15,255,0]." },
                "brightness": { "type": "number", "minimum": 0, "maximum": 1, "description": "Fraction, e.g. 0.4 for 40%. Zero switches off." },
                "effect": { "type": "string", "enum": ["static", "breathe", "rainbow", "candle"] },
                "transition_ms": { "type": "integer", "minimum": 0, "maximum": 60000, "description": "Fade duration, default 400 ms." }
            }),
            &[],
        ),
        f(
            "ambient_toggle",
            "Invert the speaker's rear light power like a short button press. For explicit on or off use ambient_set.",
            json!({}),
            &[],
        ),
        f(
            "ambient_next_effect",
            "Turn on the rear strip and cycle to the next effect: static, breathe, rainbow, candle.",
            json!({}),
            &[],
        ),
        f(
            "dnd_set",
            "Turn do-not-disturb (all lights off) on or off.",
            json!({ "on": { "type": "boolean" } }),
            &["on"],
        ),
    ]
}

/// A request to queue a named song can also contain "включи" or "следующую".
/// Keep the destructive play and skip actions out of reach for that turn.
struct QueueRequest {
    enqueue: bool,
    next: bool,
    single: bool,
}

impl QueueRequest {
    fn parse(request: &str) -> Self {
        let text = request
            .to_lowercase()
            .split(|c: char| !c.is_alphanumeric())
            .filter(|s| !s.is_empty())
            .collect::<Vec<_>>()
            .join(" ");
        let contains = |phrases: &[&str]| phrases.iter().any(|phrase| text.contains(phrase));
        let single = contains(&[
            "любую песню",
            "любой трек",
            "одну песню",
            "один трек",
            "одну композицию",
            "следующим треком",
            "следующей песней",
            "следующей композицией",
        ]);
        let next = contains(&[
            "следующим треком",
            "следующей песней",
            "следующей композицией",
            "после текущ",
            "после этой песни",
            "после этого трека",
            "поставь следующим",
            "поставь следующей",
            "включи следующим",
            "включи следующей",
            "добавь следующим",
            "добавь следующей",
            "добавь следующими",
            "в начало очереди",
        ]) || (single && contains(&["следующую", "следующий"]));
        let enqueue = next || contains(&["в очередь", "в конец очереди"]);
        Self {
            enqueue,
            next,
            single,
        }
    }

    fn prepare(&self, name: &str, args: &mut Value) -> Result<(), String> {
        if self.enqueue && (name == "music_play" || (name == "media" && args["cmd"] == "next")) {
            return Err(
                "Keep the current track playing. Use music_enqueue for this request.".into(),
            );
        }
        if name == "music_enqueue" && args.is_object() {
            if self.next {
                args["at"] = json!("next");
            }
            if self.single {
                args["max"] = json!(1);
            }
        }
        Ok(())
    }
}

impl Thinker {
    /// Answers one delegated request or ends the current conversation.
    /// `context`: facts about the place and time for the instructions.
    pub fn answer(
        &self,
        request: &str,
        recent: &[Turn],
        context: &str,
        mcp: &crate::mcp::Catalog,
        cancelled: &AtomicBool,
    ) -> Result<Answer, String> {
        let mut prompt = String::new();
        if !recent.is_empty() {
            prompt += "<conversation>\n";
            for t in recent {
                prompt += &format!(
                    "{}: {}\n",
                    if t.user { "user" } else { "assistant" },
                    t.text
                );
            }
            prompt += "</conversation>\n";
        }
        prompt += &format!("<request>{request}</request>");
        let hass_enabled = hass::configured();
        let mut home: Option<hass::Home> = None;
        let mut instructions = format!(
            "You are the thinking part of a voice assistant in a smart speaker. The voice model hands you the user's request \
             (as it understood it) and the recent conversation; what you write is spoken to the user as the assistant's own words.\n\
             - Answer in the language the user speaks (usually Russian), in one to three short conversational sentences.\n\
             - Plain speech only: no markdown, lists, URLs or citations. Say numbers, times and dates the way people say them.\n\
             - Use the tools to act on the speaker (alarms, timers, volume, music, rear light, do-not-disturb) and confirm briefly what you did.\n\
             - For a countdown on this speaker use timer_start once, with total seconds and optional label. Always use timer_list for time remaining or to identify the timer before cancelling. Use timer_dismiss to stop a ringing timer. Ask if the duration or the intended timer is unclear. Never guess or repeat a start after an uncertain result.\n\
             - For a wake-up or an alarm at a local clock time use alarm_set once per requested alarm. Preserve requested dates, repeat days and labels. For today or tomorrow pass the relative date directly. For other relative dates or a request to wake up in a number of minutes, use local_now from alarm_list to calculate the date and time. Ask when the time or schedule is ambiguous. Use alarm_list to identify the right alarm before editing, toggling or deleting, and ask if several match. Use alarm_dismiss to stop a ringing alarm. Confirm the returned schedule and, if enabled, the next local time. Never retry a write with an uncertain result.\n\
             - Use ambient_* for the speaker's own rear strip (подсветка, задняя полоска, амбилайт). If dnd is true, the strip stays dark until do-not-disturb ends. Explain this and leave DND alone unless explicitly asked. If output is sim or error, report the hardware is unavailable.\n\
             - To add music to the queue use music_enqueue, including during phone playback. For a named artist or song \
             requested next (включи следующую песню исполнителя, следующим треком, после этой) use at next. \
             For one song by an artist use kind artist and max 1. For a plain skip with no music requested use media next. \
             Keep the current music playing even if enqueue fails. Never fall back to music_play or retry an uncertain write.\n\
             - To start music immediately use music_play (query or a ref from music_search/music_list); say what started using its display \
             string, in one short phrase. Continue with similar music (then: radio) only when the user asked for it. On an \
             error say plainly what happened (nothing found, TIDAL not signed in, no network).\n\
             - Music without a named artist, album, track or playlist (\"включи музыку\", \"поставь что-нибудь\", a mood \
             or a genre) comes only from the user's own library, never from a catalog search: their personal mixes \
             (music_list tidal:my:mixes, play the one whose title fits; for plain \"music\" any of them) or their favorite \
             tracks (music_play ref tidal:favorites:tracks, shuffled). Never put generic words (музыка, music, pop, хиты, \
             что-нибудь, a genre) into a music query.\n\
             - Use parallel_search for anything recent or any fact you are not sure of: batch the queries you need into one call \
             (web, and X for news, opinions and what people say right now); one round is usually enough.\n\
             - Read primary pages with scrape_url, inspect X posts with the X lookup tools, use Genius for song lyrics and Sefaria for Jewish primary texts.\n\
             - If you cannot do the thing, say so plainly.\n{}",
            context
        );
        if hass_enabled {
            instructions.push_str(hass::THINK);
        }
        instructions.push_str(&mcp.instructions());
        let mut input = vec![
            json!({ "type": "message", "role": "user", "content": [{ "type": "input_text", "text": prompt }] }),
        ];
        let mut forecast = None;
        let mut searched = false;
        let queue = QueueRequest::parse(request);
        for round in 0.. {
            if cancelled.load(Ordering::Acquire) {
                return Err("conversation closed".into());
            }
            let tools = if round < MAX_TOOL_ROUNDS {
                tools(self.x.keys.tweets_ready(), self.x.keys.users_ready())
            } else {
                vec![]
            };
            let mut tools = tools;
            if queue.enqueue {
                tools.retain(|t| t["name"] != "music_play");
            }
            if round < MAX_TOOL_ROUNDS {
                tools.extend(self.research.definitions(&self.x));
                if hass_enabled {
                    tools.extend(hass::definitions());
                }
                tools.extend(mcp.definitions());
            }
            // Offer a local final answer only after a data lookup. Leave the
            // other tools available for comparisons and multi-room requests.
            let display =
                forecast.is_some() || home.as_ref().map_or(searched, hass::Home::has_readings);
            let mut brief = std::borrow::Cow::Borrowed(instructions.as_str());
            if display {
                tools.push(directed::tool());
                brief.to_mut().push_str(directed::INSTRUCTIONS);
            }
            let items = self.respond(&brief, &input, &tools)?;
            // A generic delegation may convey the user's intent in free text.
            // Terminate locally without a second round trip or spoken confirmation.
            if items
                .iter()
                .any(|it| it["type"] == "function_call" && it["name"] == END_SESSION)
            {
                return Ok(Answer::EndSession);
            }
            let mut text = String::new();
            let mut called = false;
            for it in items {
                match it["type"].as_str() {
                    Some("message") => {
                        for p in it["content"].as_array().into_iter().flatten() {
                            text += p["text"].as_str().unwrap_or("");
                        }
                    }
                    Some("function_call") => {
                        if cancelled.load(Ordering::Acquire) {
                            return Err("conversation closed".into());
                        }
                        called = true;
                        let (name, args, call_id) = (
                            it["name"].as_str().unwrap_or(""),
                            it["arguments"].as_str().unwrap_or("{}"),
                            it["call_id"].clone(),
                        );
                        let mut args: Value = serde_json::from_str(args).unwrap_or(Value::Null);
                        if display && name == directed::NAME {
                            return spoken_answer(
                                args["speech"].as_str().unwrap_or_default(),
                                &args["cues"],
                                forecast.as_ref(),
                                home,
                            );
                        }
                        let out = match name {
                            n if n.starts_with("mcp__") && round < MAX_TOOL_ROUNDS => {
                                let mut result = mcp.call(n, &args);
                                if let Ok(data) = &mut result {
                                    if n.ends_with("__openmeteo_get_forecast") {
                                        forecast
                                            .get_or_insert_with(directed::Forecast::default)
                                            .prepare(data);
                                    }
                                }
                                result
                            }
                            "hass_list" | "hass_control" if hass_enabled => home
                                .get_or_insert_with(hass::Home::default)
                                .call(name, &args),
                            "parallel_search" => {
                                let result = self.tool(name, &args);
                                searched |= result.is_ok();
                                result
                            }
                            _ => queue
                                .prepare(name, &mut args)
                                .and_then(|_| self.tool(name, &args)),
                        }
                        .unwrap_or_else(|e| format!("Error: {e}"));
                        // HTTP arguments and responses may contain authorization or private content.
                        log::info!("think tool {name} -> {} characters", out.chars().count());
                        input.push(json!({ "type": "function_call", "call_id": call_id, "name": name, "arguments": it["arguments"] }));
                        input.push(json!({ "type": "function_call_output", "call_id": call_id, "output": out }));
                    }
                    _ => {}
                }
            }
            if !called {
                return spoken_answer(&text, &Value::Null, forecast.as_ref(), home);
            }
        }
        unreachable!()
    }

    fn tool(&self, name: &str, a: &Value) -> Result<String, String> {
        let d = |svc: &str, m: &str, p: Value| (self.device)(svc, m, p).map(|v| v.to_string());
        match name {
            "parallel_search" => self.parallel_search(a),
            "timer_start" => crate::timer::start(&self.device, a).map(|v| v.to_string()),
            "timer_list" => d("maind", "timer.list", Value::Null),
            "timer_cancel" => crate::timer::cancel(&self.device, a).map(|v| v.to_string()),
            "timer_dismiss" => d("maind", "timer.dismiss", Value::Null),
            "alarm_set" => d("maind", "alarm.set", a.clone()),
            "alarm_list" => d("maind", "alarm.list", Value::Null),
            "alarm_delete" => d("maind", "alarm.delete", a.clone()),
            "alarm_dismiss" => d("maind", "alarm.dismiss", Value::Null),
            "volume_get" => d("maind", "volume.get", Value::Null),
            "volume_set" => d(
                "maind",
                "volume.set",
                json!({ "level": a["level"].as_u64().unwrap_or(0).min(100) }),
            ),
            "media" => {
                let mut p = json!({ "cmd": a["cmd"], "source": "assistant" });
                for k in ["position_ms", "delta_ms", "on", "mode"] {
                    if !a[k].is_null() {
                        p[k] = a[k].clone();
                    }
                }
                d("mediad", "media.command", p)
            }
            "music_search" | "music_play" | "music_list" | "music_enqueue" | "music_queue"
            | "music_like" => {
                let method = format!("music.{}", &name["music_".len()..]);
                let mut p = match a {
                    Value::Object(m) => Value::Object(m.clone()),
                    _ => json!({}),
                };
                if name == "music_search" {
                    // Speech needs only a few hits; keep the tool output small.
                    if p["limit"].is_null() {
                        p["limit"] = json!(5);
                    }
                }
                d("mediad", &method, p)
            }
            "music_now" => d("mediad", "media.status", Value::Null).map(|s| {
                let v: Value = serde_json::from_str(&s).unwrap_or(Value::Null);
                json!({ "source": v["source"], "app": v["app"], "context": v["context"],
                        "item": v["item"], "queue": v["queue"], "active": v["active"],
                        "state": v["players"].as_array().and_then(|ps| ps.iter()
                            .find(|p| p["id"] == v["active"])).map(|p| p["state"].clone()) })
                .to_string()
            }),
            "ring_music_get" => d("maind", "ring.music.get", Value::Null),
            "ring_music_set" => d("maind", "ring.music", json!({"style":a["style"]})),
            "ambient_get" => d(ls_ipc::services::AMBILIGHTD, "ambient.get", Value::Null),
            "ambient_set" => d(ls_ipc::services::AMBILIGHTD, "ambient.set", a.clone()),
            "ambient_toggle" => d(ls_ipc::services::AMBILIGHTD, "ambient.toggle", Value::Null),
            "ambient_next_effect" => d(
                ls_ipc::services::AMBILIGHTD,
                "ambient.next_effect",
                Value::Null,
            ),
            "dnd_set" => d("maind", "dnd.set", json!({ "on": a["on"] })),
            other => self.research.call(other, a, &self.search, &self.x),
        }
    }

    fn parallel_search(&self, a: &Value) -> Result<String, String> {
        let list = a["searches"]
            .as_array()
            .ok_or("parallel_search requires a searches array")?;
        if list.is_empty() || list.len() > MAX_SEARCHES {
            return Err(format!("parallel_search takes 1-{MAX_SEARCHES} searches"));
        }
        let mut seen = std::collections::HashSet::new();
        let searches: Vec<&Value> = list.iter().filter(|s| seen.insert(s.to_string())).collect();
        let results: Vec<Value> = std::thread::scope(|sc| {
            let handles: Vec<_> = searches
                .iter()
                .map(|s| sc.spawn(move || self.one_search(s)))
                .collect();
            handles
                .into_iter()
                .map(|h| {
                    h.join()
                        .unwrap_or_else(|_| json!({ "error": "search crashed" }))
                })
                .collect()
        });
        let ok = results.iter().filter(|r| r.get("error").is_none()).count();
        Ok(json!({ "result_sets": results, "success_count": ok, "error_count": results.len() - ok }).to_string())
    }

    fn one_search(&self, s: &Value) -> Value {
        let query = s["query"].as_str().unwrap_or("").trim().to_string();
        let source = match s["source"]
            .as_str()
            .unwrap_or("")
            .trim()
            .to_lowercase()
            .as_str()
        {
            "duckduckgo" | "ddg" | "web" | "" => "duckduckgo",
            "x" | "twitter" | "x/twitter" => "x",
            other => {
                return json!({ "query": query, "source": other, "error": "source must be duckduckgo or x" })
            }
        };
        let mut out = json!({ "query": query, "source": source });
        if query.is_empty() {
            out["error"] = json!("query required");
            return out;
        }
        let pages = s["max_pages"].as_u64().unwrap_or(1) as u32;
        let res = if source == "duckduckgo" {
            out["provider"] = json!("DuckDuckGo");
            self.search
                .search(&query, s["max_results"].as_u64().unwrap_or(5) as usize)
                .map(|hits| {
                    json!(hits
                        .iter()
                        .map(|h| json!({ "title": h.title, "url": h.url, "snippet": h.snippet }))
                        .collect::<Vec<_>>())
                })
        } else if s["search_type"].as_str() == Some("users") {
            out["provider"] = json!("GetXAPI");
            out["search_type"] = json!("users");
            self.x.users(&query, pages)
        } else {
            let (provider, r) =
                self.x
                    .tweets(&query, s["query_type"].as_str().unwrap_or("Latest"), pages);
            out["provider"] = json!(provider);
            r
        };
        match res {
            Ok(d) => out["data"] = d,
            Err(e) => out["error"] = json!(e),
        }
        out
    }

    /// One streamed Responses call; returns its finished output items.
    fn respond(
        &self,
        instructions: &str,
        input: &[Value],
        tools: &[Value],
    ) -> Result<Vec<Value>, String> {
        let mut body = json!({
            "model": self.model, "instructions": instructions, "input": input,
            "store": false, "stream": true, "parallel_tool_calls": false,
            "reasoning": { "effort": self.effort },
        });
        if !tools.is_empty() {
            body["tools"] = json!(tools);
            body["tool_choice"] = json!("auto");
        }
        let mut force = false;
        loop {
            let c = self.tokens.creds(force)?;
            let r = self
                .agent
                .post(RESPONSES_URL)
                .config()
                .timeout_global(Some(Duration::from_secs(90)))
                .build()
                .header("Authorization", &format!("Bearer {}", c.token))
                .header("ChatGPT-Account-ID", &c.account)
                .header("Accept", "text/event-stream")
                .header("OpenAI-Beta", "responses=experimental")
                .header("originator", "codex_cli_rs")
                .header("session_id", &crate::net::uuid())
                .send_json(&body)
                .map_err(|e| format!("{}: {e}", self.model))?;
            let status = r.status().as_u16();
            if status == 401 && !force {
                force = true;
                continue;
            }
            if status / 100 != 2 {
                let mut r = r;
                let detail = r
                    .body_mut()
                    .with_config()
                    .limit(400)
                    .read_to_string()
                    .unwrap_or_default();
                return Err(format!("{}: HTTP {status} {}", self.model, detail.trim()));
            }
            let reader = std::io::BufReader::new(r.into_body().into_reader());
            let mut items = Vec::new();
            for line in reader.lines() {
                let line = line.map_err(|e| e.to_string())?;
                let Some(data) = line.strip_prefix("data:") else {
                    continue;
                };
                let Ok(ev) = serde_json::from_str::<Value>(data.trim()) else {
                    continue;
                };
                match ev["type"].as_str().unwrap_or("") {
                    "response.output_item.done" => items.push(ev["item"].clone()),
                    "response.completed" => return Ok(items),
                    "response.failed" | "error" => {
                        return Err(format!(
                            "{} failed: {}{}",
                            self.model,
                            ev["message"].as_str().unwrap_or(""),
                            ev["response"]["error"]["message"].as_str().unwrap_or("")
                        ))
                    }
                    _ => {}
                }
            }
            return Err("the model's reply ended early".into());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn weather_tool_metadata_stays_out_of_the_live_voice_channel() {
        let definition = directed::tool();
        assert_eq!(definition["name"], "weather_reply");
        let speech = "На улице пятьдесят один градус мороза.";
        let args = json!({"speech":speech,"cues":[
            {"phrase":"пятьдесят один","show":"temperature","value":-51}
        ]});
        let forecast = directed::Forecast::default();
        let Answer::Directed(text, _) = spoken_answer(
            args["speech"].as_str().unwrap(),
            &args["cues"],
            Some(&forecast),
            None,
        )
        .unwrap() else {
            panic!("expected display cues")
        };
        let messages =
            crate::gptlive::append_messages(&text, crate::session::Channel::Speak, Some("d"));
        assert_eq!(messages.len(), 1);
        assert_eq!(messages[0]["content"][0]["text"], speech);
        assert_eq!(messages[0]["delegation_item_id"], "d");
        assert!(!messages[0].to_string().contains("temperature"));
        for invalid in [Value::Null, json!("invalid"), json!([{"show":"unknown"}])] {
            assert!(
                matches!(spoken_answer(speech, &invalid, Some(&forecast), None),
                Ok(Answer::Forecast(s)) if s == speech)
            );
        }
        assert!(spoken_answer(" ", &args["cues"], Some(&forecast), None).is_err());
    }

    #[test]
    fn named_song_next_preserves_cast_and_limits_artist_expansion() {
        let queue = QueueRequest::parse(
            "Мойша, включи следующую песню и, допустим, любую песню Канье Уэста",
        );
        let mut args = json!({"query":"Kanye West", "kind":"artist"});
        assert!(queue.prepare("music_play", &mut args).is_err());
        assert!(queue.prepare("media", &mut json!({"cmd":"next"})).is_err());
        queue.prepare("music_enqueue", &mut args).unwrap();
        assert_eq!(
            args,
            json!({"query":"Kanye West","kind":"artist","at":"next","max":1})
        );
    }

    #[test]
    fn queue_additions_and_transport_are_distinct() {
        let mut args = json!({"ref":"tidal:artist:25022","max":3});
        let add = QueueRequest::parse("Добавь три трека Ye в очередь");
        assert!(add.prepare("music_play", &mut args).is_err());
        add.prepare("music_enqueue", &mut args).unwrap();
        assert_eq!(args, json!({"ref":"tidal:artist:25022","max":3}));
        let followup = QueueRequest::parse("Следующую именно. Следующим треком");
        followup.prepare("music_enqueue", &mut args).unwrap();
        assert_eq!(args["at"], "next");
        let skip = QueueRequest::parse("Включи следующую песню");
        skip.prepare("media", &mut json!({"cmd":"next"})).unwrap();
        let play = QueueRequest::parse("Включи любую песню Канье Уэста");
        play.prepare("music_play", &mut args).unwrap();
    }

    #[test]
    fn live_delegations_route_local_tools() {
        let agent = crate::net::agent(None, Duration::from_secs(1)).unwrap();
        let thinker = Thinker {
            agent: agent.clone(),
            tokens: Arc::new(TokenSource::new(Default::default(), agent.clone(), false)),
            search: Arc::new(Search::new(agent.clone())),
            x: Arc::new(XSearch::new(agent.clone(), Default::default())),
            research: crate::tools::Tools::new(agent, &crate::Config::default()).unwrap(),
            device: Arc::new(|svc, method, p| {
                assert_eq!(
                    svc,
                    if method.starts_with("ambient.") {
                        "ambilightd"
                    } else {
                        "maind"
                    }
                );
                Ok(json!({"method":method, "params":p}))
            }),
            model: String::new(),
            effort: String::new(),
        };
        let definitions = tools(false, false);
        let set = json!({"on":true, "brightness":0.4, "color":[0,0,255,0], "effect":"breathe", "transition_ms":800});
        for (name, method, params) in [
            ("alarm_list", "alarm.list", Value::Null),
            (
                "alarm_set",
                "alarm.set",
                json!({"time":"07:30","date":"tomorrow"}),
            ),
            ("alarm_delete", "alarm.delete", json!({"id":1})),
            ("alarm_dismiss", "alarm.dismiss", Value::Null),
            ("ring_music_get", "ring.music.get", Value::Null),
            ("ring_music_set", "ring.music", json!({"style":"polar"})),
            ("ambient_get", "ambient.get", Value::Null),
            ("ambient_set", "ambient.set", set),
            ("ambient_toggle", "ambient.toggle", Value::Null),
            ("ambient_next_effect", "ambient.next_effect", Value::Null),
        ] {
            assert!(definitions.iter().any(|d| d["name"] == name));
            let out = thinker.tool(name, &params).unwrap();
            assert_eq!(
                serde_json::from_str::<Value>(&out).unwrap(),
                json!({"method":method,"params":params})
            );
        }
        assert!(thinker.tool("ambient_dnd", &json!({"on":false})).is_err());
    }
}
