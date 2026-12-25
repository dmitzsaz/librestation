use super::*;
use serde_json::json;
use std::sync::mpsc;
use std::time::Duration;

fn tmp_sock(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("ls-ipc-test-{}-{name}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    dir.join("s.sock")
}

#[test]
fn request_response_and_events() {
    let path = tmp_sock("rr");
    let (tx, rx) = mpsc::channel::<ServerMsg>();
    let server = Server::bind(&path, tx, |m| m).unwrap();

    // Daemon loop: echo params back, emit an event after each request.
    let s = server.clone();
    std::thread::spawn(move || {
        for m in rx {
            if let ServerMsg::Request { client, req } = m {
                if req.method == "echo" {
                    // The implicit subscription overlaps the client’s explicit prefix.
                    s.subscribe(client, "test.echoed");
                    s.reply(client, req.id, Ok(req.params.clone()));
                    s.emit("test.echoed", req.params);
                } else {
                    s.reply(client, req.id, Err(RpcError::no_method(&req.method)));
                }
            }
        }
    });

    let (etx, erx) = mpsc::channel();
    let c = Client::connect(&path, move |e| etx.send(e).unwrap(), || {}).unwrap();
    c.subscribe(&["test."]).unwrap();
    let r = c
        .call("echo", json!({"a": 1}), Duration::from_secs(2))
        .unwrap();
    assert_eq!(r, json!({"a": 1}));
    let ev = erx.recv_timeout(Duration::from_secs(2)).unwrap();
    assert_eq!(ev.event, "test.echoed");
    let err = c
        .call("nope", Value::Null, Duration::from_secs(2))
        .unwrap_err();
    assert_eq!(err.code, RpcError::NO_METHOD);
    assert!(erx.try_recv().is_err());
    assert_eq!(
        c.call("ping", Value::Null, Duration::from_secs(2)).unwrap(),
        json!("pong")
    );
}

#[test]
fn unsubscribed_client_gets_no_events() {
    let path = tmp_sock("unsub");
    let (tx, rx) = mpsc::channel::<ServerMsg>();
    let server = Server::bind(&path, tx, |m| m).unwrap();
    let (etx, erx) = mpsc::channel();
    let c = Client::connect(&path, move |e| etx.send(e).unwrap(), || {}).unwrap();
    // Wait until the server registered the client.
    assert!(matches!(
        rx.recv_timeout(Duration::from_secs(2)),
        Ok(ServerMsg::Connected(_))
    ));
    server.emit("x.y", json!(1));
    assert!(erx.recv_timeout(Duration::from_millis(200)).is_err());
    drop(c);
}

#[test]
fn link_reconnects() {
    let path = tmp_sock("link");
    let (ltx, lrx) = mpsc::channel::<LinkEvent>();
    let link = Link::spawn("t", path.clone(), vec!["a.".into()], ltx, |e| e);
    assert!(!link.is_connected());

    let (tx, rx) = mpsc::channel::<ServerMsg>();
    let server = Server::bind(&path, tx, |m| m).unwrap();
    let s = server.clone();
    std::thread::spawn(move || {
        for m in rx {
            if let ServerMsg::Request { client, req } = m {
                s.reply(client, req.id, Ok(json!(req.method)));
            }
        }
    });
    let next = || lrx.recv_timeout(Duration::from_secs(5)).unwrap();
    assert!(matches!(next(), LinkEvent::Connected));
    let first = link.generation().unwrap();
    assert_eq!(link.call("hello", Value::Null).unwrap(), json!("hello"));
    link.reset(first);
    assert!(matches!(next(), LinkEvent::Disconnected));
    assert!(matches!(next(), LinkEvent::Connected));
    assert_ne!(link.generation().unwrap(), first);
    assert!(link.call_on(first, "hello", Value::Null).is_err());
    server.emit("a.b", json!(2));
    assert!(matches!(next(), LinkEvent::Event(e) if e.event=="a.b" && e.data==2));
}

#[test]
fn outgoing_roundtrip() {
    let ev = Outgoing::Event(Event {
        event: "e".into(),
        data: json!({"id": 3}),
    });
    let s = serde_json::to_string(&ev).unwrap();
    assert_eq!(serde_json::from_str::<Outgoing>(&s).unwrap(), ev);
    let r = Outgoing::Response {
        id: 4,
        result: Some(json!(null)),
        error: None,
    };
    let s = serde_json::to_string(&r).unwrap();
    assert!(matches!(
        serde_json::from_str::<Outgoing>(&s).unwrap(),
        Outgoing::Response { id: 4, .. }
    ));
}

#[test]
fn slow_subscriber_never_blocks_emit_and_is_dropped() {
    use std::io::Write;
    let path = tmp_sock("slow");
    let (tx, rx) = mpsc::channel::<ServerMsg>();
    let server = Server::bind(&path, tx, |m| m).unwrap();
    // A raw peer that subscribes and then never reads.
    let mut peer = std::os::unix::net::UnixStream::connect(&path).unwrap();
    peer.write_all(b"{\"id\":1,\"method\":\"subscribe\",\"params\":{\"topics\":[\"*\"]}}\n")
        .unwrap();
    let client = match rx.recv_timeout(Duration::from_secs(2)).unwrap() {
        ServerMsg::Connected(c) => c,
        m => panic!("{m:?}"),
    };
    let t0 = std::time::Instant::now();
    while server.is_connected(client) && t0.elapsed() < Duration::from_secs(10) {
        let e = std::time::Instant::now();
        server.emit("x", json!("a".repeat(4096)));
        assert!(
            e.elapsed() < Duration::from_millis(50),
            "emit blocked {:?}",
            e.elapsed()
        );
    }
    // Eventually shut down (queue full or write timeout) and removed.
    let t1 = std::time::Instant::now();
    while server.is_connected(client) && t1.elapsed() < Duration::from_secs(5) {
        std::thread::sleep(Duration::from_millis(10));
    }
    assert!(!server.is_connected(client));
}

#[test]
fn concurrent_writers_never_mix_a_file() {
    let dir = tempfile::tempdir().unwrap();
    let path = &dir.path().join("settings.json");
    std::fs::write(path, "{}").unwrap();
    std::thread::scope(|s| {
        for n in 0..4u64 {
            s.spawn(move || {
                for i in 0..25 {
                    // Different lengths: a mixed file is no JSON.
                    let text = "x".repeat((n * 1000 + i) as usize);
                    save_settings(Some(path), &[(&format!("writer{n}"), json!([i, text]))])
                        .unwrap();
                }
            });
        }
    });
    let saved: Value = serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap();
    for n in 0..4 {
        assert_eq!(saved[format!("writer{n}")][0], 24, "a lost update");
    }
    assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 1);
}
