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

struct Daemon(Child, PathBuf);

impl Drop for Daemon {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
        let _ = std::fs::remove_dir_all(&self.1);
    }
}

#[test]
fn search_revalidate_stream_and_control() {
    let server = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}", server.local_addr().unwrap());
    let http = thread::spawn(move || {
        let mut writer = WavWriter::new(
            Cursor::new(vec![]),
            WavSpec {
                channels: 1,
                rate: 16000,
                format: SampleFormat::S16,
            },
        )
        .unwrap();
        writer.write_s16(&vec![500; 48000]).unwrap();
        let wav = writer.finish().unwrap().into_inner();
        let catalog = json!({"tracks":[
            {"audio":{"path":"02. Ёж.wav","url":"/v1/files/02.%20%D0%81%D0%B6.wav",
                "size":wav.len(), "sha256":"abc"},
             "metadata":{"duration_ms":3000,"tags":{"artist":"Тест","title":"Ёж","album":"Лес"}},
             "lyrics":[{"url":"/must-not-fetch"}],"embedding":{"url":"/must-not-fetch"}},
            {"audio":{"path":"Ежевика.flac","url":"/v1/files/b.flac","size":10,"sha256":"def"}},
            {"audio":{"path":"Ёж.mp3","url":"http://invalid.example/file","size":1000,"sha256":"bad"}}
        ]}).to_string();
        for n in 0..5 {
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
            if n == 4 {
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
    let dir = PathBuf::from(format!("/tmp/ls-auvren-{}", std::process::id()));
    std::fs::create_dir(&dir).unwrap();
    let config = dir.join("config.json");
    std::fs::write(
        &config,
        json!({"mode":"sim","outputs":{"audio":true},
        "music":{"auvren":{"url":url,"pcm":"invalid-in-sim"}}})
        .to_string(),
    )
    .unwrap();
    let child = Command::new(env!("CARGO_BIN_EXE_mediad"))
        .arg("--config")
        .arg(config)
        .env("LS_RUN_DIR", &dir)
        .spawn()
        .unwrap();
    let _daemon = Daemon(child, dir.clone());
    let timeout = Duration::from_secs(3);
    let until = Instant::now() + timeout;
    let client = loop {
        if let Ok(c) = Client::connect(dir.join("mediad.sock"), |_| {}, || {}) {
            break c;
        }
        assert!(Instant::now() < until);
        thread::sleep(Duration::from_millis(10));
    };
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
    http.join().unwrap();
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
    let token = call("focus.acquire", json!({"app":"test"}));
    assert_eq!(wait("paused")["item"], played["now"]);
    call("focus.release", token);
    assert_eq!(wait("playing")["active"], "auvren");
    call("media.command", json!({"cmd":"stop"}));
    assert!(wait("stopped")["item"].is_null());
}
