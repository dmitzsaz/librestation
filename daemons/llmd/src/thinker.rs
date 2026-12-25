//! The thinking side of the assistant: when GPT-Live delegates a request, a Codex model on the
//! same ChatGPT subscription (the Responses API behind the Codex CLI) answers it with tools —
//! web/page, X, Genius, Sefaria and HTTP tools, plus the station itself
//! (timers, volume, music, rear light, do-not-disturb). What it writes is
//! handed back to the voice and spoken.

pub mod external;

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
use std::time::{Duration, Instant};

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
    /// From a forecast lookup, so its numbers are of the weather.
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

/// `parallel_search` combines DuckDuckGo and X queries in one call, run concurrently.
/// While DuckDuckGo is down, the hosted search takes its place.
fn search_tools(down: bool, x_tweets: bool, x_users: bool) -> Vec<Value> {
    let hosted = down.then(|| json!({ "type": "web_search" }));
    let mut sources = Vec::new();
    if !down {
        sources.push("duckduckgo");
    }
    if x_tweets {
        sources.push("x");
    }
    if sources.is_empty() {
        return hosted.into_iter().collect();
    }
    let mut props = json!({
        "query": { "type": "string", "minLength": 1, "description": "Focused search query." },
        "source": { "type": "string", "enum": sources, "description": "duckduckgo for web pages, x for X/Twitter." },
        "max_results": { "type": "integer", "minimum": 1, "maximum": 10, "description": "DuckDuckGo results per query; default 5." },
    });
    if x_tweets {
        props["query"]["description"] = json!(
            "Focused search query. X supports exact phrases, from:user, OR, hashtags and filters."
        );
        props["query_type"] = json!({ "type": "string", "enum": ["Latest", "Top"], "description": "X tweet order; default Latest." });
        props["max_pages"] = json!({ "type": "integer", "minimum": 1, "maximum": 5, "description": "X pages per query (~20 tweets each); default 1." });
    }
    if x_users {
        props["search_type"] = json!({ "type": "string", "enum": ["tweets", "users"], "description": "X search target; default tweets." });
    }
    let searches = json!({
        "type": "function", "name": "parallel_search", "strict": false,
        "description": "Run up to 10 searches at once: pass a searches array, each entry with a query and one of the listed sources. Results come back in order, each with data or an error.",
        "parameters": { "type": "object", "required": ["searches"], "properties": {
            "searches": { "type": "array", "minItems": 1, "maxItems": MAX_SEARCHES,
                          "items": { "type": "object", "properties": props, "required": ["query", "source"] } } } },
    });
    hosted.into_iter().chain([searches]).collect()
}

const ALARM_TIME_PATTERN: &str = "^([01][0-9]|2[0-3]):[0-5][0-9]$";

/// Capabilities for a live voice request. Research and MCP stay private.
fn station_tools() -> Vec<Value> {
    let provider = json!({"type":"string","minLength":1,"description":"Only when the user names a service. Use its ID from music_providers."});
    let f = |name: &str, desc: &str, props: Value, required: &[&str]| {
        json!({ "type": "function", "name": name, "description": desc, "strict": false,
                "parameters": { "type": "object", "properties": props, "required": required } })
    };
    vec![
        f(
            END_SESSION,
            "Immediately end this voice conversation in silence if the current user asks the assistant to stop speaking or listening. Use as the first and only call. Never for quotes, other sessions, media, timers or alarms.",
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
                "time": { "type": "string", "pattern": ALARM_TIME_PATTERN, "description": "24-hour time HH:MM on this speaker, required when creating an alarm" },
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
            "Control playback on the speaker. Use next only for skipping the current track. Use music_enqueue to play a requested song next. Use music_now for player commands and music_providers for catalog capabilities. When supported, \
             seek: position_ms (absolute) or delta_ms (+/- relative, e.g. -10000 = back 10 s); restart: current track from \
             the beginning (\"play it again\"); shuffle: on; repeat: mode off|all|one (\"repeat this song\" = one).",
            json!({
                "player": { "type":"string", "minLength":1, "description":"Only when the user chose a player by name. Defaults to the active player." },
                "cmd": { "type": "string", "enum": ["play", "pause", "play_pause", "stop", "next", "previous", "seek", "restart", "shuffle", "repeat"] },
                "position_ms": { "type": "integer", "minimum": 0 },
                "delta_ms": { "type": "integer" },
                "on": { "type": "boolean" },
                "mode": { "type": "string", "enum": ["off", "all", "one"] },
            }),
            &["cmd"],
        ),
        f(
            "music_providers",
            "Discover available services, their player IDs, supported kinds, features and library refs. Use before selecting a specific service or browsing the user's library. Use only refs returned by that service. Skip unavailable services.",
            json!({}),
            &[],
        ),
        f(
            "music_search",
            "Search for music. Names are searched as written: when the user said a Latin-script name in \
             Russian (\"Рэдиохэд\", \"Мьюз\"), pass the original spelling as query (\"Radiohead\") and other likely \
             spellings in alt_queries (tried in order until something is found). Returns top_hit and per-type pages of \
             items, each with ref (pass it to music_play / music_list) and display (say that). \
             For an album by a known artist, include both artist and album in the query and request type album.",
            json!({
                "provider": provider,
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
             For unnamed music, discover personal mixes or favorite tracks with music_providers. Give either ref (from a search or list; \
             or current / current:album / current:artist for what plays now) or query (+ kind; same transliteration \
             rules and alt_queries as music_search). kind any (default) takes the best hit. For an artist, mode: \
             top_tracks (default), radio (similar music), all (whole discography), latest (newest full album only, never a single). \
             For the last track or release of an artist, music_list both singles and albums, compare the first of each \
             by date and play the newer ref. \
             start: {index} (0-based) or {ref} of a track inside an album/playlist. For a single numbered song, \
             find the album, use music_list to get that track, then play its ref. then: stop (default) — set radio ONLY \
             if the user asked to continue with similar music. takeover defaults to true (a phone casting gets \
             disconnected). Returns context, now (the first track), length and up to 3 alternatives — confirm briefly \
             with the display strings, mention an alternative only if the hit looks doubtful.",
            json!({
                "provider": provider,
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
             singles | compilations | similar | radio; playlist/mix → tracks; track → radio. For the user's own library, \
             first use music_providers and pass a library ref such as playlists or mixes. Play a selected item's ref.",
            json!({
                "provider": provider,
                "ref": { "type": "string" },
                "what": { "type": "string", "enum": ["tracks", "top_tracks", "albums", "singles", "compilations", "similar", "radio"] },
                "offset": { "type": "integer", "minimum": 0 },
                "limit": { "type": "integer", "minimum": 1, "maximum": 100 },
            }),
            &["ref"],
        ),
        f(
            "music_enqueue",
            "Add music without interrupting playback, in the active queue, including playback from a phone. Never replace a failed enqueue with play or skip, and never repeat one with an uncertain result. Use at next for the track \
             immediately after the current one and end to append. Give a ref or query+kind as in music_play. \
             For one song by an artist use kind artist and max 1. Returns the number added.",
            json!({
                "provider": provider,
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
            json!({
                "provider": provider,
                "before": { "type": "integer", "minimum": 0, "maximum": 20 }, "after": { "type": "integer", "minimum": 0, "maximum": 20 } }),
            &[],
        ),
        f(
            "music_now",
            "What plays now: source (local or a phone app), context (album/playlist/artist), item (track with ref, \
             artists, album), queue position, player IDs and playback commands.",
            json!({}),
            &[],
        ),
        f(
            "music_like",
            "Add (on: true) or remove (on: false) a track/album/artist/playlist to the user's favorites; ref defaults to \
             the current track.",
            json!({
                "provider": provider,
                "ref": { "type": "string" }, "on": { "type": "boolean" } }),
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

/// No dynamic service/method forwarding. Unknown names have no station handler.
pub(crate) fn station_tool(
    device: &DeviceCall,
    name: &str,
    a: &Value,
) -> Option<Result<Value, String>> {
    Some(match name {
        "timer_start" => crate::timer::start(device, a),
        "timer_list" => device("maind", "timer.list", Value::Null),
        "timer_cancel" => crate::timer::cancel(device, a),
        "timer_dismiss" => device("maind", "timer.dismiss", Value::Null),
        "alarm_set" => device("maind", "alarm.set", a.clone()),
        "alarm_list" => device("maind", "alarm.list", Value::Null),
        "alarm_delete" => device("maind", "alarm.delete", a.clone()),
        "alarm_dismiss" => device("maind", "alarm.dismiss", Value::Null),
        "volume_get" => device("maind", "volume.get", Value::Null),
        "volume_set" => device("maind", "volume.set", json!({ "level": a["level"] })),
        "media" => {
            let mut p = json!({ "cmd": a["cmd"], "source": "assistant" });
            for k in ["player", "position_ms", "delta_ms", "on", "mode"] {
                if !a[k].is_null() {
                    p[k] = a[k].clone();
                }
            }
            device("mediad", "media.command", p)
        }
        "music_providers" => device("mediad", "music.providers", Value::Null),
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
            let result = device("mediad", &method, p);
            if let ("music_play", Ok(reply)) = (name, &result) {
                let (device, item) = (device.clone(), reply["now"]["ref"].clone());
                if item.is_string() {
                    std::thread::spawn(move || {
                        std::thread::sleep(STUCK);
                        press_play(&device, &item);
                    });
                }
            }
            result
        }
        "music_now" => device("mediad", "media.status", Value::Null).map(|v| {
            json!({ "source": v["source"], "app": v["app"], "context": v["context"],
                    "item": v["item"], "queue": v["queue"], "active": v["active"],
                    "players": v["players"].as_array().into_iter().flatten()
                        .map(|p|json!({"id":p["id"],"caps":p["caps"]})).collect::<Vec<_>>(),
                    "state": v["players"].as_array().and_then(|ps| ps.iter()
                        .find(|p| p["id"] == v["active"])).map(|p| p["state"].clone()) })
        }),
        "ring_music_get" => device("maind", "ring.music.get", Value::Null),
        "ring_music_set" => device("maind", "ring.music", json!({"style":a["style"]})),
        "ambient_get" => device(ls_ipc::services::AMBILIGHTD, "ambient.get", Value::Null),
        "ambient_set" => device(ls_ipc::services::AMBILIGHTD, "ambient.set", a.clone()),
        "ambient_toggle" => device(ls_ipc::services::AMBILIGHTD, "ambient.toggle", Value::Null),
        "ambient_next_effect" => device(
            ls_ipc::services::AMBILIGHTD,
            "ambient.next_effect",
            Value::Null,
        ),
        // Nothing at all would mean the schedule.
        "dnd_set" if !a["on"].is_boolean() => Err("on must be true or false".into()),
        "dnd_set" => device("maind", "dnd.set", json!({ "on": a["on"] })),
        _ => return None,
    })
}

/// A track starts within three seconds or so.
const STUCK: Duration = Duration::from_secs(6);

/// The TIDAL receiver sometimes loads a track and never starts it. The play
/// button gets it going. Leave everything else alone, above all a pause.
fn press_play(device: &DeviceCall, item: &Value) -> bool {
    let Ok(status) = device("mediad", "media.status", Value::Null) else {
        return false;
    };
    let player = status["players"]
        .as_array()
        .and_then(|all| all.iter().find(|p| p["id"] == status["active"]));
    let stuck = status["item"]["ref"] == *item
        && player.is_some_and(|p| {
            p["state"] == "buffering" && p["position_ms"].as_u64().unwrap_or(0) == 0
        });
    if stuck {
        log::warn!("music: the track has not started, pressing play");
        let play = json!({"cmd":"play","player":status["active"],"source":"assistant"});
        let _ = device("mediad", "media.command", play);
    }
    stuck
}

/// A round of the model takes a few seconds.
const ROUND: Duration = Duration::from_secs(30);
/// The same when only its closing words are missing.
const WRAP_UP: Duration = Duration::from_secs(6);

/// What to say about music that has just been started.
fn now_playing(out: &str) -> Option<String> {
    let out: Value = serde_json::from_str(out).ok()?;
    let name = out["now"]["display"].as_str().filter(|n| !n.is_empty())?;
    Some(format!("Включаю {name}."))
}

/// Station tools that change something.
fn writes(name: &str) -> bool {
    matches!(
        name,
        "timer_start"
            | "timer_cancel"
            | "timer_dismiss"
            | "alarm_set"
            | "alarm_delete"
            | "alarm_dismiss"
            | "volume_set"
            | "media"
            | "music_play"
            | "music_enqueue"
            | "music_like"
            | "ring_music_set"
            | "ambient_set"
            | "ambient_toggle"
            | "ambient_next_effect"
            | "dnd_set"
            | "hass_control"
    )
}

/// Said when a change was made and the model fell silent after it. "It
/// failed" would invite the user to ask for the same change again.
const CUT_SHORT: &str = "Команда выполнена, но закончить ответ не удалось.";

const NO_MUSIC: &str = "answer_without_music";

fn no_music_tool() -> Value {
    json!({
        "type": "function", "name": NO_MUSIC, "strict": false,
        "description": "Use it in three cases only. The user did not ask to start any music, for example asked a question about an album, a song or an artist: give the full spoken answer. \
                        Only the user can choose: no song, artist, album or description was given and there are no personal mixes or favorites, or different songs bear the named title and the conversation does not tell which. Then ask one short question. \
                        music_now or the queue shows that the requested music is already there: confirm it. Never use it to say that music was not found or cannot be played.",
        "parameters": { "type": "object", "required": ["answer"], "additionalProperties": false,
            "properties": { "answer": { "type": "string", "description": "What to say or ask, in the language of the user." } } }
    })
}

/// Said when music was asked for and the thinker has not started any.
const NOT_STARTED: &str = "Найти эту музыку не удалось. Подскажи о ней что-нибудь ещё.";
/// Failures to start music that another search or ref can cure. Anything else
/// is uncertain or needs the user.
const CURABLE: &[&str] = &[
    "\"not_found\"",
    "\"unavailable\"",
    "\"bad_params\"",
    "\"not_supported\"",
    "-32602",
];
const NOT_STARTED_RULE: &str = "No start has been confirmed yet. This speaker has full access to the music catalog and needs no library, file or permission. \
     If an earlier attempt may have gone through, check music_now or the queue first and do not repeat it if it did. Otherwise call music_play now with the ref of the requested song or album, or music_enqueue if the user asked to hear it next or later, or search for it once more if you have not found it: by its words or a description on the web, by its title or artist in the catalog. If the song was described and you are not sure which one it is, start the most likely one that fits the words, their language and the other clues, and say so.";

/// One delegated request and what the thinker may use for it.
pub struct Request<'a> {
    pub text: &'a str,
    pub recent: &'a [Turn],
    /// Facts about the place and time for the instructions.
    pub context: &'a str,
    pub mcp: &'a crate::mcp::Catalog,
    /// Music was asked for, so it must be looked up and started.
    pub look_up: bool,
    /// Does this reply give up on music that the user wants to hear?
    pub refused: &'a dyn Fn(&str) -> bool,
    pub cancelled: &'a AtomicBool,
}

impl Thinker {
    /// Answers the request or ends the current conversation.
    pub fn answer(&self, request: Request) -> Result<Answer, String> {
        let Request {
            text: request,
            recent,
            context,
            mcp,
            mut look_up,
            refused,
            cancelled,
        } = request;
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
        // Without the line about the user's own accounts the model refused half
        // of the requests for a song: it waited for an authorization that
        // nobody asks for. Told about them it played 24 of 24.
        let mut instructions = format!(
            "You are the thinking part of a voice assistant in a smart speaker. The voice model hands you the user's request \
             (as it understood it) and the recent conversation; what you write is spoken to the user as the assistant's own words.\n\
             - Answer in the language the user speaks (usually Russian), in one to three short conversational sentences.\n\
             - The user only talks to the speaker and hears it. There is no chat, no correspondence and no way to type or send anything, so never offer that. \
             The conversation so far is given to you, as speech recognition heard it.\n\
             - Plain speech only: no markdown, lists, URLs or citations. Say numbers, times and dates the way people say them.\n\
             - Use the tools to act on the speaker (alarms, timers, volume, music, rear light, do-not-disturb) and confirm briefly what you did.\n\
             - For a countdown on this speaker use timer_start once, with total seconds and optional label. Always use timer_list for time remaining or to identify the timer before cancelling. Use timer_dismiss to stop a ringing timer. Ask if the duration or the intended timer is unclear. Never guess or repeat a start after an uncertain result.\n\
             - For a wake-up or an alarm at a local clock time use alarm_set once per requested alarm. Preserve requested dates, repeat days and labels. For today or tomorrow pass the relative date directly. For other relative dates or a request to wake up in a number of minutes, use local_now from alarm_list to calculate the date and time. Ask when the time or schedule is ambiguous. Use alarm_list to identify the right alarm before editing, toggling or deleting, and ask if several match. Use alarm_dismiss to stop a ringing alarm. Confirm the returned schedule and, if enabled, the next local time. Never retry a write with an uncertain result.\n\
             - Use ambient_* for the speaker's own rear strip (подсветка, задняя полоска, амбилайт). If dnd is true, the strip stays dark until do-not-disturb ends. Explain this and leave DND alone unless explicitly asked. If output is sim or error, report the hardware is unavailable.\n\
             - For a request to play the song just discussed, resolve its title and artist from the recent conversation. If clear, use both in a track query without naming a provider unless the user chose one. If ambiguous, ask which song. Never substitute the current player item for the discussed track.\n\
             - Music comes from the services connected to this speaker. All of them are the user's own: accounts they have signed in to and pay for, or their \
             own files. Everything that music_search returns, from any service, is already authorized for playback here, there is nothing to connect, upload \
             or ask permission for. music_play is the play button of their player.\n\
             - When a request combines music with other actions such as a timer, volume or light, do those first and start the music last.\n\
             - If music cannot be started, say plainly what happened (nothing found, sign-in required, no network).\n\
             - Titles come from speech recognition and may be misheard: compare them \
             with the songs of the named album or artist. Never start a different song instead of the requested one.\n\
             - A song can be described or quoted, even sung, instead of named. The catalog knows titles and artists only, so words from a song \
             never go to music_search. Find out on the web which song it is, then play or queue it by its title and artist. If the user only wants to know which song it is, just say so. Speech recognition garbles sung words, above all \
             slang, names and foreign words: work out what was really sung, search for two or three of the clearest short fragments, each on its \
             own with the word lyrics or текст песни, and compare what you find with everything that was sung. The words are in the language of the song: \
             Russian words are not from an English one. A song that has only the topic in common is not a match, so search again with other fragments first.\n\
             - When the user says that the wrong song plays, or asks where the right one is, an apology or the name of what plays is no answer. Rule that song out, \
             put together every clue from the whole conversation, search again and play the right one.\n\
             - For a named service or personal library, use music_providers to discover available features and library refs. \
             Never invent refs. For unnamed music or a mood, prefer personal mixes (music_list, then music_play) \
             or favorite tracks from that library. If neither is available ask for an artist, song or album. \
             Never send generic words like music or a genre as a track query.\n\
             - For anything recent or any fact you are not sure of use web_search if you have it, otherwise parallel_search: batch the queries \
             you need into one call (web, and X for news, opinions and what people say right now); one round is usually enough.\n\
             - Read primary pages with scrape_url when snippets are not enough.\n\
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
        // For a request to play music: what has been done about it.
        let (mut started, mut failed) = (false, false);
        let (mut reminded, mut must_call) = (false, look_up);
        let (mut playing, mut acted) = (None, false);
        for round in 0.. {
            if cancelled.load(Ordering::Acquire) {
                return Err("conversation closed".into());
            }
            let mut tools = Vec::new();
            let down = self.search.down();
            if round < MAX_TOOL_ROUNDS {
                tools = station_tools();
                tools.extend(search_tools(
                    down,
                    self.x.keys.tweets_ready(),
                    self.x.keys.users_ready(),
                ));
                tools.extend(self.research.definitions(&self.x));
                if hass_enabled {
                    tools.extend(hass::definitions());
                }
                tools.extend(mcp.definitions());
            }
            // The classifier can take "расскажи про альбом" for a request to play.
            if reminded {
                tools.push(no_music_tool());
            }
            // Offer a local final answer only after a data lookup. Leave the
            // other tools available for comparisons and multi-room requests.
            // Music that is still silent needs no answer yet.
            let display = !(look_up && !started)
                && (forecast.is_some() || home.as_ref().map_or(searched, hass::Home::has_readings));
            let mut brief = std::borrow::Cow::Borrowed(instructions.as_str());
            if display {
                tools.push(directed::tool());
                brief.to_mut().push_str(directed::INSTRUCTIONS);
            }
            let required = std::mem::take(&mut must_call);
            let limit = if playing.is_some() { WRAP_UP } else { ROUND };
            let asked = Instant::now();
            let mut reply = self.respond(&brief, &input, &tools, required, limit);
            if let Err(e) = &reply {
                // The music plays already. Do not keep the user waiting for words.
                if let Some(playing) = playing {
                    log::warn!("thinker: no closing words: {e}");
                    return Ok(Answer::Speak(playing));
                }
                // The service can go silent. Nothing of this round has run yet.
                if asked.elapsed() >= limit && !cancelled.load(Ordering::Acquire) {
                    log::warn!("thinker: no reply, asking again: {e}");
                    reply = self.respond(&brief, &input, &tools, required, limit);
                }
            }
            let items = match reply {
                Err(e) if acted => {
                    log::warn!("thinker: no closing words: {e}");
                    return Ok(Answer::Speak(CUT_SHORT.into()));
                }
                reply => reply?,
            };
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
                        let args: Value = serde_json::from_str(args).unwrap_or(Value::Null);
                        if reminded && name == NO_MUSIC {
                            let answer = args["answer"].as_str().unwrap_or_default();
                            log::info!("thinker: no music was asked for");
                            return spoken_answer(answer, &Value::Null, forecast.as_ref(), home);
                        }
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
                                .call(name, &args)
                                .map(|v| v.to_string()),
                            "parallel_search" => {
                                let result = self.parallel_search(&args);
                                searched |= result.is_ok();
                                result
                            }
                            _ => self.tool(name, &args),
                        }
                        .unwrap_or_else(|e| format!("Error: {e}"));
                        let error = out.starts_with("Error: ");
                        acted |= !error && writes(name);
                        started |= !error
                            && match name {
                                "music_play" | "music_enqueue" => true,
                                "media" => !matches!(args["cmd"].as_str(), Some("pause" | "stop")),
                                _ => false,
                            };
                        failed |= error
                            && matches!(name, "music_play" | "music_enqueue")
                            && !CURABLE.iter().any(|reason| out.contains(reason));
                        if name == "music_play" {
                            playing = now_playing(&out).or(playing);
                        }
                        // HTTP arguments and responses may contain authorization or private content.
                        log::info!("think tool {name} -> {} characters", out.chars().count());
                        input.push(json!({ "type": "function_call", "call_id": call_id, "name": name, "arguments": it["arguments"] }));
                        input.push(json!({ "type": "function_call_output", "call_id": call_id, "output": out }));
                    }
                    Some("web_search_call") => {
                        searched = true;
                        log::info!("think tool web_search");
                        input.push(it);
                    }
                    Some("reasoning") if down => input.push(it),
                    _ => {}
                }
            }
            // Go on in the same exchange, so that finished calls are not repeated.
            if !called
                && !(look_up || started || failed || text.trim().is_empty())
                && forecast.is_none()
                && home.is_none()
                && round + 1 < MAX_TOOL_ROUNDS
                && refused(&text)
            {
                log::warn!("thinker: refused to play music, asking again");
                look_up = true;
            }
            // The model can find the song and then claim that it has no access
            // to it. This is a music speaker, so make it finish the job.
            if !called && look_up && !started && !failed {
                if reminded || round + 1 >= MAX_TOOL_ROUNDS {
                    return Ok(Answer::Speak(NOT_STARTED.into()));
                }
                reminded = true;
                must_call = true;
                log::info!("thinker: no music started, reminding");
                input.push(json!({ "type": "message", "role": "developer", "content": [{ "type": "input_text", "text": NOT_STARTED_RULE }] }));
                continue;
            }
            if !called {
                return match spoken_answer(&text, &Value::Null, forecast.as_ref(), home) {
                    Err(_) if acted => Ok(Answer::Speak(CUT_SHORT.into())),
                    answer => answer,
                };
            }
        }
        unreachable!()
    }

    fn tool(&self, name: &str, a: &Value) -> Result<String, String> {
        match station_tool(&self.device, name, a) {
            Some(result) => result.map(|v| v.to_string()),
            None => self.research.call(name, a, &self.x),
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
                .map(|hits| json!(hits))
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
        required: bool,
        limit: Duration,
    ) -> Result<Vec<Value>, String> {
        let mut body = json!({
            "model": self.model, "instructions": instructions, "input": input,
            "store": false, "stream": true, "parallel_tool_calls": false,
            "reasoning": { "effort": self.effort },
        });
        if !tools.is_empty() {
            body["tools"] = json!(tools);
            if tools.iter().any(|t| t["type"] == "web_search") {
                // What the hosted search found is kept only in there.
                body["include"] = json!(["reasoning.encrypted_content"]);
            }
            body["tool_choice"] = json!(if required { "required" } else { "auto" });
        }
        let mut force = false;
        loop {
            let c = self.tokens.creds(force)?;
            let asked = Instant::now();
            let r = self
                .agent
                .post(RESPONSES_URL)
                .config()
                .timeout_global(Some(limit))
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
            // Where a stalled reply stopped tells the network from the model.
            let answered = asked.elapsed();
            let (mut heard, mut last) = (answered, "headers".to_owned());
            let reader = std::io::BufReader::new(r.into_body().into_reader());
            let mut items = Vec::new();
            for line in reader.lines() {
                let line = line.map_err(|e| {
                    format!(
                        "{e}, headers after {} ms, last {last} after {} ms",
                        answered.as_millis(),
                        heard.as_millis()
                    )
                })?;
                heard = asked.elapsed();
                let Some(data) = line.strip_prefix("data:") else {
                    continue;
                };
                let Ok(ev) = serde_json::from_str::<Value>(data.trim()) else {
                    continue;
                };
                let kind = ev["type"].as_str().unwrap_or("");
                kind.clone_into(&mut last);
                match kind {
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
    fn the_hosted_search_stands_in_for_duckduckgo() {
        let offered = |down, x| {
            let tools = search_tools(down, x, false);
            let hosted = tools.iter().any(|t| t["type"] == "web_search");
            let sources = tools.iter().find(|t| t["name"] == "parallel_search");
            let sources = sources.map(|t| {
                t["parameters"]["properties"]["searches"]["items"]["properties"]["source"]["enum"]
                    .clone()
            });
            (hosted, sources)
        };
        assert_eq!(offered(false, false), (false, Some(json!(["duckduckgo"]))));
        assert_eq!(
            offered(false, true),
            (false, Some(json!(["duckduckgo", "x"])))
        );
        assert_eq!(offered(true, true), (true, Some(json!(["x"]))));
        assert_eq!(offered(true, false), (true, None));
    }

    #[test]
    fn started_music_can_be_announced_without_the_model() {
        let out = json!({"now":{"display":"Хозяин леса — Король и Шут"}}).to_string();
        let said = now_playing(&out);
        assert_eq!(said.unwrap(), "Включаю Хозяин леса — Король и Шут.");
        assert!(now_playing("Error: not found").is_none());
    }

    #[test]
    fn play_is_pressed_only_for_a_track_that_never_started() {
        let item = json!("tidal:track:1");
        for (state, position, current, expected) in [
            ("buffering", json!(0), "tidal:track:1", true),
            ("buffering", Value::Null, "tidal:track:1", true),
            ("buffering", json!(9000), "tidal:track:1", false),
            ("buffering", json!(0), "tidal:track:2", false),
            ("paused", json!(0), "tidal:track:1", false),
            ("playing", json!(0), "tidal:track:1", false),
        ] {
            let pressed = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
            let seen = pressed.clone();
            let device: DeviceCall = std::sync::Arc::new(move |_, method, params| {
                if method == "media.command" {
                    assert_eq!(
                        (&params["cmd"], &params["player"]),
                        (&json!("play"), &json!("tidal"))
                    );
                    seen.store(true, Ordering::Relaxed);
                }
                Ok(json!({"active":"tidal","item":{"ref":current},
                    "players":[{"id":"tidal","state":state,"position_ms":position}]}))
            });
            assert_eq!(press_play(&device, &item), expected);
            assert_eq!(pressed.load(Ordering::Relaxed), expected);
        }
    }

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
    fn live_delegations_route_local_tools() {
        let agent = crate::net::agent(None, Duration::from_secs(1)).unwrap();
        let thinker = Thinker {
            agent: agent.clone(),
            tokens: Arc::new(TokenSource::new(Default::default(), agent.clone(), false)),
            search: Arc::new(Search::new(agent.clone(), Duration::from_secs(1))),
            x: Arc::new(XSearch::new(agent.clone(), Default::default())),
            research: crate::tools::Tools::new(agent, &crate::Config::default()).unwrap(),
            device: Arc::new(|svc, method, p| {
                assert_eq!(
                    svc,
                    if method.starts_with("ambient.") {
                        "ambilightd"
                    } else if method.starts_with("music.") {
                        "mediad"
                    } else {
                        "maind"
                    }
                );
                Ok(json!({"method":method, "params":p}))
            }),
            model: String::new(),
            effort: String::new(),
        };
        let definitions = station_tools();
        let set = json!({"on":true, "brightness":0.4, "color":[0,0,255,0], "effect":"breathe", "transition_ms":800});
        for (name, method, params) in [
            ("music_providers", "music.providers", Value::Null),
            (
                "music_list",
                "music.list",
                json!({"ref":"library:playlists:mine"}),
            ),
            (
                "music_enqueue",
                "music.enqueue",
                json!({"query":"Artist","kind":"artist","at":"next","max":1}),
            ),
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
