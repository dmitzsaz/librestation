use super::*;
use music::{Choose, Request, Title};

fn choose(pick: impl Fn(&str, &[String]) -> Option<usize> + Send + Sync + 'static) -> Choose {
    Arc::new(move |_, heard, names| pick(heard, names))
}

/// Picks any of these names from what the catalog offers.
fn knows(wanted: &'static [&'static str]) -> Choose {
    choose(|_, names| names.iter().position(|n| wanted.contains(&n.as_str())))
}

fn play(
    kind: &'static str,
    query: &str,
    from: Option<&'static str>,
    of: Option<&str>,
    device: &DeviceCall,
    choose: &Choose,
) -> Option<Action> {
    let title = Title::new(NamedPlay, kind, query.into(), from, of.map(str::to_owned));
    let target = Target::Playback(Request::Title(title));
    Action::prepare(&target, NamedPlay, device, choose)
}

/// A station with one music service. `answer` gives what the catalog finds.
fn tidal(
    status: Value,
    answer: impl Fn(&str, &Value) -> Value + Send + Sync + 'static,
) -> (DeviceCall, mpsc::Receiver<Value>) {
    let (tx, played) = mpsc::channel();
    let device: DeviceCall = Arc::new(move |_, method, params| {
        Ok(match method {
            "media.status" => status.clone(),
            "music.providers" => json!({"default":"tidal","providers":[
                {"available":true,"features":["play","search"],"name":"tidal","player":"tidal"}]}),
            "music.play" => {
                tx.send(params).unwrap();
                json!({"now":{"display":"x"}})
            }
            _ => answer(method, &params),
        })
    });
    (device, played)
}

fn silence() -> Value {
    json!({"players":[],"active":null})
}

fn playing(item: Value) -> Value {
    json!({"active":"tidal","players":[{"id":"tidal","state":"playing"}],"item":item})
}

#[test]
fn an_artist_is_found_by_the_credits_when_the_name_is_spelled_as_heard() {
    let (device, played) = tidal(silence(), |_, params| {
        assert_eq!(params["types"], json!(["artist", "album", "track"]));
        let floyd = json!([{"name":"Pink Floyd","ref":"tidal:artist:9706"}]);
        json!({"artists":{"items":[
            {"kind":"artist","name":"Shepa Floyd","ref":"tidal:artist:1"}]},
        "albums":{"items":[
            {"kind":"album","title":"The Wall","ref":"tidal:album:3","artists":floyd}]},
        "tracks":{"items":[
            {"kind":"track","title":"Пинк Флойд","ref":"tidal:track:4","artists":[{"name":"OG BUDA","ref":"tidal:artist:2"}]},
            {"kind":"track","title":"Money","ref":"tidal:track:5","artists":floyd}]}})
    });
    let run = |pick: Option<usize>| {
        let choose = choose(move |_, names| {
            let offered = [
                "artist Shepa Floyd",
                "artist Pink Floyd",
                "artist OG BUDA",
                "album The Wall",
                "song Пинк Флойд",
                "song Money",
            ];
            assert_eq!(names, offered);
            pick
        });
        play("artist", "пинк флойд", None, None, &device, &choose)
    };
    run(Some(1)).unwrap().execute(&device).unwrap();
    assert_eq!(played.try_recv().unwrap()["ref"], "tidal:artist:9706");
    // None of them: never play somebody else instead.
    assert!(run(None).is_none());
}

#[test]
fn the_newest_release_is_by_the_artist_that_the_user_listens_to() {
    let artist = |name, id| json!({"kind":"artist","name":name,"ref":id});
    let status = json!({"players":[],"active":null,"listened":[
        {"name":"madk1d"}]});
    let (device, played) = tidal(status, move |method, params| match method {
        "music.search" => json!({"artists":{"items":[
            artist("Matt Kidd", "tidal:artist:2"), artist("madk1d", "tidal:artist:1")]}}),
        "music.get" => json!({"release_date":match params["ref"].as_str().unwrap() {
            "tidal:album:20" => "2026-12-25",
            _ => "2026-03-01",
        }}),
        "music.list" => {
            assert_eq!(params["ref"], "tidal:artist:1");
            let release = |id, year, available| json!({"kind":"album","title":"x","ref":id,"year":year,"available":available});
            json!({"items":match params["what"].as_str().unwrap() {
                "singles" => vec![release("tidal:album:19", 2027, false),
                    release("tidal:album:20", 2026, true), release("tidal:album:21", 2026, true)],
                _ => vec![release("tidal:album:10", 2026, true)],
            }})
        }
        _ => panic!("unexpected {method}"),
    });
    let run = |kind, heard: &str| {
        let mut title = Title::new(NamedPlay, kind, heard.into(), None, None);
        title.newest = true;
        let target = Target::Playback(Request::Title(title));
        let action = Action::prepare(&target, NamedPlay, &device, &nobody()).unwrap();
        action.execute(&device).unwrap();
        played.try_recv().unwrap()["ref"].clone()
    };
    assert_eq!(run("track", "Мэтт Кида"), "tidal:album:20");
    assert_eq!(run("track", "Маккида"), "tidal:album:20");
    assert_eq!(run("album", "Мэтт Кида"), "tidal:album:10");
}

#[test]
fn a_song_is_found_even_if_it_was_taken_for_an_artist() {
    let (tx, searched) = mpsc::channel();
    let (device, played) = tidal(silence(), move |_, params| {
        let query = params["query"].as_str().unwrap();
        tx.send(query.to_owned()).unwrap();
        let track = |title, artist: &str, id| {
            json!({"kind":"track","title":title,"ref":id,"display":format!("{title} — {artist}"),
                "artists":[{"name":artist,"ref":"tidal:artist:1"}]})
        };
        if query == "Сико мод" {
            return json!({"tracks":{"items":[]}});
        }
        json!({"tracks":{"items":[
            track("Cars", "The Cars", "tidal:track:3"),
            track("SICKO MODE", "Travis Scott", "tidal:track:1"),
            track("Drive", "The Cars", "tidal:track:2"),
            track("Drive", "The Cars", "tidal:track:4")]}})
    });
    let mode = choose(|heard, names| {
        assert_eq!(heard, "Сико мод");
        names
            .iter()
            .position(|n| n == "song SICKO MODE — Travis Scott")
    });
    let run = |kind, query| {
        let action = play(kind, query, None, None, &device, &mode);
        action.unwrap().execute(&device).unwrap();
        played.try_recv().unwrap()["ref"].clone()
    };
    // Nothing in Russian letters, but found in Latin ones.
    assert_eq!(run("artist", "Сико мод"), "tidal:track:1");
    let mut queries: Vec<_> = searched.try_iter().collect();
    queries.sort();
    assert_eq!(queries, ["siko mod", "Сико мод"]);
    // Said in full: the model is not needed.
    assert_eq!(run("track", "Drive The Cars"), "tidal:track:2");
}

#[test]
fn a_song_of_the_current_album_is_not_taken_from_another_one() {
    let now = json!({"ref":"tidal:track:1","album":{"ref":"tidal:album:7"}});
    let (device, played) = tidal(playing(now), |method, params| {
        assert_eq!(
            (method, &params["ref"]),
            ("music.list", &json!("tidal:album:7"))
        );
        let song = |title: &str, id| json!({"kind":"track","title":title,"display":format!("{title} — Don Toliver"),"ref":id});
        json!({"items":[song("Headache", "tidal:track:1"),
            song("SURREAL (feat. SAILORR)", "tidal:track:2")]})
    });
    let run = |query, pick: Option<usize>| {
        let choose = choose(move |_, names| {
            assert_eq!(names.len(), 2);
            pick
        });
        play("track", query, Some("album"), None, &device, &choose)
    };
    run("So real", Some(1)).unwrap().execute(&device).unwrap();
    let sent = played.try_recv().unwrap();
    // The rest of the album follows.
    assert_eq!(sent["ref"], "tidal:album:7");
    assert_eq!(sent["start"]["ref"], "tidal:track:2");
    // No artist is known here to ask about.
    assert!(run("Sorry", None).is_none());
    // Said right: the guests need not be named.
    assert!(run("Surreal", None).is_some());
}

#[test]
fn a_misheard_song_is_found_among_the_songs_of_its_artist() {
    let (device, played) = tidal(silence(), |method, params| {
        let song = |title: &str, artist: &str, id| json!({"kind":"track","title":title,"display":format!("{title} — {artist}"),"ref":id});
        if method == "music.list" {
            assert_eq!(params["ref"], "tidal:artist:9");
            return json!({"items":[song("Body", "Don Toliver", "tidal:track:1"),
                song("SURREAL", "Don Toliver", "tidal:track:2")]});
        }
        match params["query"].as_str().unwrap() {
            "don tolivera" => json!({"albums":{"items":[
                {"kind":"album","title":"OCTANE","display":"OCTANE — Don Toliver","ref":"tidal:album:1",
                 "artists":[{"kind":"artist","name":"Don Toliver","ref":"tidal:artist:9"}]}]}}),
            "Sorry от Дон Толивера" => {
                json!({"tracks":{"items":[song("Sorry", "Justin Bieber", "tidal:track:5")]}})
            }
            _ => json!({}),
        }
    });
    let run = |choose: Choose| {
        let query = "Sorry от Дон Толивера";
        play("track", query, None, Some("Дон Толивера"), &device, &choose).unwrap()
    };
    let song = run(knows(&["artist Don Toliver", "SURREAL — Don Toliver"]));
    song.execute(&device).unwrap();
    assert_eq!(played.try_recv().unwrap()["ref"], "tidal:track:2");
    // No such song by the known artist: ask instead of guessing.
    let action = run(knows(&["artist Don Toliver"]));
    assert_eq!(action.outcome(), "unknown_title");
    assert_eq!(
        action.execute(&device).unwrap(),
        "Не удалось найти такую песню у Don Toliver. Как она называется?"
    );
    assert!(played.try_recv().is_err());
}

#[test]
fn a_song_that_only_one_of_the_services_has_is_found_by_its_album_or_artist() {
    const TYLER: &str = "Tyler, The Creator";
    // All services have the album, but only one has the song.
    let album = |service: &str| {
        json!({"kind":"album","title":"IGOR","display":format!("IGOR — {TYLER}"),
            "ref":format!("{service}:album:1"),
            "artists":[{"name":TYLER,"ref":format!("{service}:artist:1")}]})
    };
    for (of, listed, owner) in [
        ("Igor", true, "auvren"),
        ("Igor", false, "auvren"),
        ("Тайлер, зе Криэйтор", false, "auvren"),
        // Any service that mediad knows about, not just the two of today.
        ("Igor", true, "third"),
        ("Igor", false, "third"),
        ("Тайлер, зе Криэйтор", false, "third"),
    ] {
        let (tx, played) = mpsc::channel();
        let song = json!({"kind":"track","title":"BOYFRIEND","display":format!("BOYFRIEND — {TYLER}"),
            "ref":format!("{owner}:track:7"),
            "album":{"title":"IGOR","ref":format!("{owner}:album:1")},
            "artists":[{"name":TYLER,"ref":format!("{owner}:artist:1")}]});
        let device: DeviceCall = Arc::new(move |_, method, params| {
            Ok(match method {
                "media.status" => silence(),
                "music.providers" => {
                    let services = ["tidal", "auvren", "third"].map(
                        |name| json!({"available":true,"features":["play","search"],"name":name}),
                    );
                    json!({"default":"tidal","providers":services})
                }
                "music.search" => {
                    let titled = params["query"].as_str().unwrap().contains("Boyfriend");
                    match params["provider"].as_str().unwrap() {
                        service if titled && service == owner => json!({"tracks":{"items":[song]}}),
                        "tidal" if titled => json!({"tracks":{"items":[
                            {"kind":"track","title":"Boyfriend","display":"Boyfriend — Justin Bieber",
                             "ref":"tidal:track:5","artists":[{"name":"Justin Bieber","ref":"tidal:artist:5"}]}]}}),
                        _ if titled => json!({}),
                        service => json!({"albums":{"items":[album(service)]}}),
                    }
                }
                "music.list" if listed && params["ref"] == format!("{owner}:album:1") => {
                    json!({"items":[song]})
                }
                "music.list" => json!({"items":[{"kind":"track","title":"EARFQUAKE",
                    "display":format!("EARFQUAKE — {TYLER}"),"ref":"tidal:track:2"}]}),
                "music.play" => {
                    tx.send(params["ref"].clone()).unwrap();
                    json!({"now":{"display":"x"}})
                }
                _ => panic!("unexpected {method}"),
            })
        });
        // Never the right song: it has to be found without the model.
        let choose = knows(&["artist Tyler, The Creator"]);
        let action = play("track", "Boyfriend", None, Some(of), &device, &choose);
        action.unwrap().execute(&device).unwrap();
        let expected = format!("{owner}:track:7");
        assert_eq!(played.try_recv().unwrap(), expected, "{of} {listed}");
    }
}

#[test]
fn an_album_is_found_among_the_albums_and_namesakes_yield_to_what_plays() {
    let toliver = || json!({"kind":"artist","name":"Don Toliver","ref":"tidal:artist:9"});
    let now = json!({"ref":"tidal:track:1","artists":[toliver()]});
    let (device, played) = tidal(playing(now), move |method, params| {
        if method == "music.list" {
            assert_eq!(params["ref"], "tidal:artist:9");
            assert_eq!(params["what"], "albums");
            return json!({"items":[
                {"kind":"album","title":"OCTANE","ref":"tidal:album:1"},
                {"kind":"album","title":"NITROUS","ref":"tidal:album:2"}]});
        }
        match params["query"].as_str().unwrap() {
            "Дона Толивера" => json!({"artists":{"items":[toliver()]}}),
            "War Hero" => json!({
                "artists":{"items":[{"kind":"artist","name":"War Hero","ref":"tidal:artist:3"}]},
                "tracks":{"items":[{"kind":"track","title":"War Hero (feat. X)","ref":"tidal:track:7",
                    "artists":[toliver()]}]}}),
            _ => json!({}),
        }
    });
    let choose = knows(&["artist Don Toliver", "NITROUS"]);
    for (kind, query, of, expected) in [
        ("album", "Найтрус", Some("Дона Толивера"), "tidal:album:2"),
        ("any", "War Hero", None, "tidal:track:7"),
    ] {
        let action = play(kind, query, None, of, &device, &choose);
        action.unwrap().execute(&device).unwrap();
        assert_eq!(played.try_recv().unwrap()["ref"], expected);
    }
}

#[test]
fn the_buttons_control_the_active_player_and_only_what_it_can_do() {
    let (tx, rx) = mpsc::channel();
    let device: DeviceCall = Arc::new(move |service, method, params| {
        assert_eq!(service, "mediad");
        if method == "media.status" {
            let caps = ["play", "pause", "stop", "next", "previous"];
            return Ok(json!({"active":"current","players":[
                {"id":"other"},{"id":"current","state":"paused","caps":caps}]}));
        }
        tx.send((method.to_owned(), params)).unwrap();
        Ok(Value::Null)
    });
    for (intent, cmd) in [
        (Play, "play"),
        (Resume, "play"),
        (Stop, "stop"),
        (Pause, "pause"),
        (Next, "next"),
        (Previous, "previous"),
    ] {
        let action = prepare(Target::Plain, intent, &device).unwrap();
        action.execute(&device).unwrap();
        let params = json!({"cmd":cmd,"player":"current","source":"assistant"});
        assert_eq!(rx.try_recv().unwrap(), ("media.command".to_owned(), params));
    }
    let radio: DeviceCall = Arc::new(|_, _, _| {
        Ok(json!({"active":"p","players":[{"id":"p","state":"playing","caps":[]}]}))
    });
    assert!(prepare(Target::Plain, Next, &radio).is_none());
}

#[test]
fn plain_play_starts_the_favorites_only_when_nothing_plays() {
    // A player loads the next track between two songs.
    for state in ["playing", "buffering"] {
        let (device, _played) = tidal(
            json!({"active":"p","players":[{"id":"p","state":state,"caps":["play"]}]}),
            |method, _| panic!("unexpected {method}"),
        );
        let action = prepare(Target::Plain, Play, &device).unwrap();
        assert_eq!(action.outcome(), "already_playing");
    }
    let device: DeviceCall = Arc::new(|_, method, params| {
        Ok(match method {
            "media.status" => silence(),
            "music.providers" => json!({"default":"custom","providers":[
                {"available":true,"features":["play"],"name":"custom",
                 "library":{"favorite_tracks":"custom:abc"}}]}),
            "music.play" => {
                assert_eq!(params, json!({"ref":"custom:abc","takeover":true}));
                json!({"now":{"display":"Air — Someone"}})
            }
            _ => panic!("unexpected {method}"),
        })
    });
    let favorites = prepare(Target::Plain, Play, &device).unwrap();
    assert_eq!(
        favorites.execute(&device).unwrap(),
        "Включаю Air — Someone."
    );
    let resume = prepare(Target::Plain, Resume, &device).unwrap();
    assert_eq!(resume.outcome(), "no_paused_player");
}

/// A player that can do everything. `changed`: another song starts meanwhile.
fn player(changed: bool) -> (DeviceCall, mpsc::Receiver<(String, Value)>) {
    use std::sync::atomic::{AtomicUsize, Ordering::SeqCst};
    let (tx, rx) = mpsc::channel();
    let reads = AtomicUsize::new(0);
    let device: DeviceCall = Arc::new(move |_, method, args| {
        let song = json!({"kind":"track","ref":"p:track:7","title":"Air",
            "artists":[{"name":"Someone"}],"display":"Air — Someone"});
        let done = match method {
            "media.status" => {
                let mut status = json!({"active":"p1","source":"local","item":song,
                    "players":[{"id":"p1","state":"playing","caps":["play","pause"]}]});
                if changed && reads.fetch_add(1, SeqCst) > 0 {
                    status["item"]["ref"] = json!("p:track:9");
                }
                return Ok(status);
            }
            "music.providers" => {
                return Ok(json!({"default":"p","providers":[
                    {"available":true,"name":"p","player":"p1","features":
                    ["play","seek","repeat","shuffle","like","search","enqueue"]}]}))
            }
            "music.search" => return Ok(json!({"tracks":{"items":[song]}})),
            "music.queue" => return Ok(json!({"items":[song,{"display":"Clouds"}]})),
            "music.like" => args.clone(),
            "music.enqueue" => json!({"added":1}),
            "music.play" => json!({"now":song}),
            "media.command" => Value::Null,
            _ => panic!("unexpected {method}"),
        };
        tx.send((method.to_owned(), args)).unwrap();
        Ok(done)
    });
    (device, rx)
}

#[test]
fn a_command_about_the_music_goes_to_the_song_that_was_meant() {
    let (device, sent) = player(false);
    let title = |intent, next| {
        let mut title = Title::new(intent, "track", "Someone Air".into(), None, None);
        title.next = next;
        Request::Title(title)
    };
    let command = |mut args: Value| {
        args["player"] = json!("p1");
        args["source"] = json!("assistant");
        args
    };
    for (request, method, args) in [
        (
            Request::Favorite(true),
            "music.like",
            json!({"ref":"p:track:7","on":true}),
        ),
        (
            Request::Favorite(false),
            "music.like",
            json!({"ref":"p:track:7","on":false}),
        ),
        (
            Request::Transport("repeat", json!({"mode":"all"})),
            "media.command",
            command(json!({"cmd":"repeat","mode":"all"})),
        ),
        (
            Request::Transport("seek", json!({"delta_ms":-35000})),
            "media.command",
            command(json!({"cmd":"seek","delta_ms":-35000})),
        ),
        (
            title(Enqueue, true),
            "music.enqueue",
            json!({"ref":"p:track:7","at":"next"}),
        ),
        (
            title(Enqueue, false),
            "music.enqueue",
            json!({"ref":"p:track:7","at":"end"}),
        ),
        (
            title(NamedPlay, false),
            "music.play",
            json!({"ref":"p:track:7","takeover":true}),
        ),
    ] {
        let action = prepare(Target::Playback(request), NamedPlay, &device).unwrap();
        assert!(sent.try_recv().is_err());
        assert!(action.execute(&device).is_some());
        assert_eq!(
            sent.try_iter().collect::<Vec<_>>(),
            [(method.to_owned(), args)]
        );
    }
    let restart = Target::Playback(Request::Transport("restart", json!({})));
    let restart = prepare(restart, Restart, &device).unwrap();
    assert_eq!(restart.outcome(), "unsupported_player");

    let fact = || Target::Answer(lights::Room::Here, None);
    for (target, intent, expected) in [
        (fact(), Now, "Сейчас играет Air — Someone."),
        (fact(), Queue, "Дальше в очереди — Clouds."),
        (fact(), Services, "Доступны p."),
        (
            Target::Playback(title(Search, false)),
            Search,
            "Air — Someone",
        ),
    ] {
        let said = prepare(target, intent, &device).unwrap().execute(&device);
        assert_eq!(said.as_deref(), Some(expected));
    }
    let (device, sent) = player(true);
    let like = Target::Playback(Request::Favorite(true));
    let said = prepare(like, Like, &device).unwrap().execute(&device);
    assert!(said.unwrap().contains("изменилось"));
    assert!(sent.try_recv().is_err());
}

#[test]
fn nothing_is_queued_behind_music_that_does_not_play_there() {
    // The first song is only in "home", the second one only in "tidal".
    let run = |home: &'static str, works: bool| {
        let (tx, sent) = mpsc::channel();
        let device: DeviceCall = Arc::new(move |_, method, params| {
            Ok(match method {
                "media.status" => silence(),
                "music.providers" => {
                    let services = ["tidal", "home"].map(|name| {
                        json!({"available":true,"features":["play","search","enqueue"],"name":name})
                    });
                    json!({"default":"tidal","providers":services})
                }
                "music.search" => {
                    let title = params["query"].as_str().unwrap();
                    let owner = if title == "First" { home } else { "tidal" };
                    if params["provider"] != owner {
                        return Ok(json!({}));
                    }
                    json!({"tracks":{"items":[
                        {"kind":"track","title":title,"ref":format!("{owner}:track:1")}]}})
                }
                _ => {
                    tx.send(method.to_owned()).unwrap();
                    if method == "music.play" && !works {
                        return Err("timeout".into());
                    }
                    json!({"now":{"display":"x"},"added":1})
                }
            })
        });
        let steps = [(NamedPlay, "First"), (Enqueue, "Second")].map(|(intent, query)| {
            let mut title = Title::new(NamedPlay, "track", query.into(), None, None);
            if intent == Enqueue {
                title.queue();
            }
            let target = Target::Playback(Request::Title(title));
            (intent, prepare(target, intent, &device).unwrap())
        });
        Action::Sequence(steps.into()).execute(&device).unwrap();
        sent.try_iter().collect::<Vec<_>>()
    };
    assert_eq!(run("tidal", true), ["music.play", "music.enqueue"]);
    assert_eq!(run("home", true), ["music.play"]);
    assert_eq!(run("tidal", false), ["music.play"]);
}
