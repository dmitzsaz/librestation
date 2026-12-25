//! Exercise the real IPC and HTTP boundaries with the simulator as audio sink.
use ls_hal::wav::{SampleFormat, WavSpec, WavWriter};
use ls_ipc::Client;
use serde_json::{json, Value};
use std::io::{BufRead, BufReader, Cursor, Write};
use std::net::TcpListener;
use std::path::PathBuf;
use std::process::{Child, Command};
use std::thread;
use std::time::{Duration, Instant};

struct Daemon(Child);

fn mediad_binary() -> PathBuf {
    // Cargo sets CARGO_BIN_EXE only for binaries of the package under test.
    let output = Command::new(env!("CARGO"))
        .args(["build", "--locked", "-p", "mediad", "--message-format=json"])
        .stderr(std::process::Stdio::inherit())
        .output()
        .unwrap();
    assert!(output.status.success());
    String::from_utf8(output.stdout)
        .unwrap()
        .lines()
        .filter_map(|line| serde_json::from_str::<Value>(line).ok())
        .find_map(|msg| msg["executable"].as_str().map(PathBuf::from))
        .unwrap()
}

const COVER: &[u8] = b"\xff\xd8\xfftest\xff\xd9";

// Symphonia reads leading ID3v2 data before probing the underlying audio.
fn tagged(wav: Vec<u8>) -> Vec<u8> {
    let mut picture = b"\0image/jpeg\0\x03\0".to_vec();
    picture.extend_from_slice(COVER);
    let mut tag = b"ID3\x03\0\0".to_vec();
    // Both lengths are below 128, so the tag size is already synchsafe.
    tag.extend_from_slice(&(10 + picture.len() as u32).to_be_bytes());
    tag.extend_from_slice(b"APIC");
    tag.extend_from_slice(&(picture.len() as u32).to_be_bytes());
    tag.extend_from_slice(&[0, 0]);
    tag.extend(picture);
    tag.extend(wav);
    tag
}

impl Drop for Daemon {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

#[test]
fn search_revalidate_stream_and_control() {
    let server = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}", server.local_addr().unwrap());
    let server_thread = thread::spawn(move || {
        let audio = |frames| {
            let mut writer = WavWriter::new(
                Cursor::new(vec![]),
                WavSpec {
                    channels: 1,
                    rate: 16000,
                    format: SampleFormat::S16,
                },
            )
            .unwrap();
            writer.write_s16(&vec![500; frames]).unwrap();
            writer.finish().unwrap().into_inner()
        };
        let wav = tagged(audio(48000));
        let intro = audio(8000);
        let catalog = json!({"tracks":[
            {"audio":{"path":"02. Ёж.wav","url":"/v1/files/02.%20%D0%81%D0%B6.wav",
                "size":wav.len(), "sha256":"abc"},
             "metadata":{"duration_ms":3000,"tags":{"artist":"Тест","title":"Ёж","album":"Лес","track":"10/10"}},
             "lyrics":[{"url":"/must-not-fetch"}],"embedding":{"url":"/must-not-fetch"}},
            {"audio":{"path":"intro.wav","url":"/v1/files/intro.wav","size":intro.len(),"sha256":"intro"},
             "metadata":{"duration_ms":500,"tags":{"artist":"Гость","album_artist":"Тест","title":"Вступление","album":"Лес","track":"2/10"}}},
            {"audio":{"path":"other.wav","url":"/v1/files/other.wav","size":10,"sha256":"other"},
             "metadata":{"tags":{"artist":"Другой","title":"Песня","album":"Лес"}}},
            {"audio":{"path":"Ежевика.flac","url":"/v1/files/b.flac","size":10,"sha256":"def"}},
            {"audio":{"path":"Ёж.mp3","url":"http://invalid.example/file","size":1000,"sha256":"bad"}}
        ]}).to_string();
        for n in 0..11 {
            let (mut client, _) = server.accept().unwrap();
            let headers = BufReader::new(&client)
                .lines()
                .map(Result::unwrap)
                .take_while(|line| !line.is_empty())
                .collect::<Vec<_>>();
            let reply = |s: &mut std::net::TcpStream, status, extra, body: &[u8]| {
                write!(
                    s,
                    "HTTP/1.1 {status}\r\nConnection: close\r\nContent-Length: {}\r\n{extra}\r\n",
                    body.len()
                )
                .unwrap();
                s.write_all(body).unwrap();
            };
            if n == 9 {
                assert_eq!(headers[0], "GET /v1/files/intro.wav HTTP/1.1");
                reply(&mut client, "200 OK", "", &intro);
            } else if n == 4 || n == 10 {
                assert_eq!(headers[0], "GET /v1/files/02.%20%D0%81%D0%B6.wav HTTP/1.1");
                reply(&mut client, "200 OK", "", &wav);
            } else {
                assert_eq!(headers[0], "GET /v1/library HTTP/1.1");
                match n {
                    0 => reply(
                        &mut client,
                        "503 Service Unavailable",
                        "Retry-After: 3\r\n",
                        &[],
                    ),
                    1 => reply(
                        &mut client,
                        "200 OK",
                        "ETag: \"snapshot\"\r\n",
                        catalog.as_bytes(),
                    ),
                    _ => {
                        assert!(headers
                            .iter()
                            .any(|v| v.eq_ignore_ascii_case("if-none-match: \"snapshot\"")));
                        reply(&mut client, "304 Not Modified", "", &[]);
                    }
                }
            }
        }
    });
    let mediad = mediad_binary();
    let dir = tempfile::tempdir_in("/tmp").unwrap();
    let config = dir.path().join("config.json");
    std::fs::write(
        &config,
        json!({"mode":"sim","outputs":{"audio":true},"url":url}).to_string(),
    )
    .unwrap();
    let timeout = Duration::from_secs(5);
    let start = || {
        let daemon = Daemon(
            Command::new(&mediad)
                .env("LS_RUN_DIR", dir.path())
                .spawn()
                .unwrap(),
        );
        let until = Instant::now() + timeout;
        loop {
            if let Ok(c) = Client::connect(dir.path().join("mediad.sock"), |_| {}, || {}) {
                if c.call("music.providers", Value::Null, timeout).unwrap()["providers"][0]
                    ["available"]
                    == true
                {
                    return (daemon, c);
                }
            }
            assert!(Instant::now() < until, "provider did not register");
            thread::sleep(Duration::from_millis(30));
        }
    };
    let _adapter = Daemon(
        Command::new(env!("CARGO_BIN_EXE_auvren-adapter"))
            .arg("--config")
            .arg(config)
            .env("LS_RUN_DIR", dir.path())
            .spawn()
            .unwrap(),
    );
    let (coordinator, client) = start();
    let call = |method, params| client.call(method, params, timeout).unwrap();
    let query = json!({"provider":"auvren","query":"missing","alt_queries":["ЕЖ"],"limit":1});
    let err = client
        .call("music.search", query.clone(), timeout)
        .unwrap_err()
        .data
        .unwrap();
    assert_eq!(err["reason"], "provider_unavailable");
    assert_eq!(err["retry_after_ms"], 3000);
    let found = call("music.search", query);
    assert_eq!(found["provider"], "auvren");
    assert_eq!(found["query"], "ЕЖ");
    assert_eq!(found["tracks"]["total"], 2);
    assert_eq!(found["tracks"]["next_offset"], 1);
    assert_eq!(found["top_hit"]["display"], "Ёж — Тест");
    assert_eq!(found["top_hit"]["ref"], "auvren:track:abc");
    assert_eq!(
        call("music.get", json!({"ref":"auvren:track:abc"})),
        found["top_hit"]
    );
    let played = call(
        "music.play",
        json!({"ref":"auvren:track:abc","wait":"playing"}),
    );
    assert_eq!(played["playing"], true);
    assert_eq!(played["now"], found["top_hit"]);
    let wait = |state: &str| {
        let until = Instant::now() + timeout;
        loop {
            let status = call("media.status", Value::Null);
            if status["players"][0]["state"] == state {
                return status;
            }
            assert!(Instant::now() < until, "{status}");
            thread::sleep(Duration::from_millis(10));
        }
    };
    let token = call("focus.acquire", json!({"app":"test","mode":"pause"}));
    let paused = wait("paused");
    let url = paused["players"][0]["metadata"]["art_url"]
        .as_str()
        .unwrap();
    assert!(url.starts_with("http://"), "{url}");
    let mut now = played["now"].clone();
    now["image"] = json!(url);
    assert_eq!(paused["item"], now);
    assert_eq!(paused["context"], now);
    assert_eq!(
        call("music.get", json!({"ref":"current"})),
        found["top_hit"]
    );
    let http: ureq::Agent = ureq::Agent::config_builder().proxy(None).build().into();
    let mut response = http.get(url).call().unwrap();
    assert_eq!(response.headers()["content-type"], "image/jpeg");
    assert_eq!(response.body_mut().read_to_vec().unwrap(), COVER);
    call("focus.release", token);
    assert_eq!(wait("playing")["active"], "auvren");
    call("media.command", json!({"cmd":"stop"}));
    let stopped = wait("stopped");
    assert!(stopped["item"].is_null());
    assert!(stopped["players"][0]["metadata"]["art_url"].is_null());
    assert!(http.get(url).call().is_err());

    let albums = call(
        "music.search",
        json!({"query":"Тест Лес", "types":["album"], "provider":"auvren"}),
    );
    let album = &albums["top_hit"];
    assert_eq!(album["tracks_count"], 2);
    assert_eq!(album["ref"], played["now"]["album"]["ref"]);
    assert_eq!(album["duration_ms"], 3500);
    assert!(albums.get("tracks").is_none());
    let list = call("music.list", json!({"ref":album["ref"]}));
    assert_eq!(list["items"][0]["title"], "Вступление");
    assert_eq!(list["items"][1]["title"], "Ёж");
    let album_play = call(
        "music.play",
        json!({"ref":album["ref"],"start":{"index":0},"wait":"playing"}),
    );
    assert_eq!(album_play["context"], *album);
    assert_eq!(album_play["now"], list["items"][0]);
    assert!(wait("playing")["players"][0]["metadata"]["art_url"].is_null());
    let until = Instant::now() + timeout;
    loop {
        let status = wait("playing");
        if status["queue"]["index"] == 1 {
            assert_eq!(status["item"]["title"], "Ёж");
            assert_eq!(status["context"]["ref"], album["ref"]);
            assert!(status["item"]["image"].is_string());
            assert_ne!(status["item"]["image"], url);
            break;
        }
        assert!(Instant::now() < until);
        thread::sleep(Duration::from_millis(10));
    }
    drop(coordinator);
    let (_restarted, client) = start();
    let call = |method, params| client.call(method, params, timeout).unwrap();
    let queue = call("music.queue", Value::Null);
    assert_eq!(queue["index"], 1);
    assert_eq!(queue["length"], 2);
    call("media.command", json!({"cmd":"next"}));
    let until = Instant::now() + timeout;
    while !call("media.status", Value::Null)["item"].is_null() {
        assert!(Instant::now() < until);
        thread::sleep(Duration::from_millis(10));
    }
    server_thread.join().unwrap();
}
