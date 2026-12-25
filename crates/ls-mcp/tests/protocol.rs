use ls_mcp::{follow, oauth, Auth, Outcome, Server, Session, Store, Wake};
use serde_json::{json, Value};
use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpListener;
use std::os::unix::fs::PermissionsExt;
use std::thread;
use url::{form_urlencoded, Url};

struct Request {
    headers: String,
    body: Vec<u8>,
}
impl Request {
    fn json(&self) -> Value {
        serde_json::from_slice(&self.body).unwrap()
    }
    fn form(&self, key: &str) -> String {
        form_urlencoded::parse(&self.body)
            .find(|(k, _)| k == key)
            .unwrap()
            .1
            .into_owned()
    }
}

type Reply = (u16, String, String);
fn json_reply(value: Value) -> Reply {
    (
        200,
        "Content-Type: application/json".into(),
        value.to_string(),
    )
}
fn reply(req: &Request, result: Value) -> Reply {
    json_reply(json!({"jsonrpc":"2.0","id":req.json()["id"],"result":result}))
}

fn serve(
    count: usize,
    f: impl Fn(usize, &str, Request) -> Reply + Send + 'static,
) -> (String, thread::JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let base = url.clone();
    let join = thread::spawn(move || {
        for (i, s) in listener.incoming().take(count).enumerate() {
            let mut s = s.unwrap();
            let mut reader = BufReader::new(&s);
            let mut headers = String::new();
            while !headers.ends_with("\r\n\r\n") {
                assert_ne!(reader.read_line(&mut headers).unwrap(), 0);
            }
            let headers = headers.to_ascii_lowercase();
            let n = headers
                .lines()
                .find_map(|s| s.strip_prefix("content-length: "))
                .unwrap_or("0")
                .parse()
                .unwrap();
            let mut body = vec![0; n];
            reader.read_exact(&mut body).unwrap();
            let (code, extra, text) = f(i, &base, Request { headers, body });
            if code == 0 {
                continue; // peer closed without sending HTTP headers
            }
            write!(s,"HTTP/1.1 {code} Test\r\n{extra}\r\nConnection: close\r\nContent-Length: {}\r\n\r\n{text}",text.len()).unwrap();
        }
    });
    (url, join)
}

fn init() -> Value {
    json!({"protocolVersion":"2025-06-18","capabilities":{"tools":{}}})
}

#[test]
fn connection_loss_retries_discovery_but_never_replays_a_tool() {
    let (url, join) = serve(6, |i, _, req| {
        let method = &req.json()["method"];
        match i {
            0 | 4 => {
                assert_eq!(method, if i == 0 { "initialize" } else { "tools/call" });
                (0, String::new(), String::new())
            }
            1 => {
                assert_eq!(method, "initialize");
                let mut data = init();
                data["serverInfo"] =
                    json!({"name":"jobs","title":"Studio","description":"Render video"});
                reply(&req, data)
            }
            2 => (202, "X-Test: accepted".into(), String::new()),
            _ => {
                assert_eq!(method, "tools/list");
                reply(
                    &req,
                    json!({"tools":[{"name":"launch","inputSchema":{"type":"object"}}]}),
                )
            }
        }
    });
    let server = Server {
        url,
        ..Server::default()
    };
    let mut session = Session::connect(&Store::default(), "test", &server).unwrap();
    assert_eq!(session.description(), "Studio — Render video");
    assert!(session.call("launch", &json!({})).is_err());
    session.refresh().unwrap();
    assert_eq!(session.description(), "Studio — Render video");
    join.join().unwrap();
}

#[test]
fn local_forecast_parser_receives_all_hours_while_voice_output_is_limited() {
    use std::time::{Duration, Instant};
    let (url, join) = serve(5, |i, _, req| match i {
        0 => reply(&req, init()),
        1 => (202, "X-Test: accepted".into(), String::new()),
        2 => reply(
            &req,
            json!({"tools":[{"name":"forecast","inputSchema":{"type":"object"}}]}),
        ),
        _ => {
            let rows: Vec<_> = (0..168).map(|h| json!({"time":format!("2026-12-{}T{:02}:00+02:00",24+h/24,h%24),"temperature_2m":12.5,"precipitation_probability":15})).collect();
            reply(&req, json!({"structuredContent":{"hourly":rows}}))
        }
    });
    let server = Server {
        url,
        ..Server::default()
    };
    let mut s = Session::connect(&Store::default(), "test", &server).unwrap();
    let end = Instant::now() + Duration::from_secs(3);
    let voice = s.read_only_until("forecast", &json!({}), end).unwrap();
    assert!(voice.ends_with("[truncated]"));
    let full = s.call_data_until("forecast", &json!({}), end).unwrap();
    let result: serde_json::Value = serde_json::from_str(&full).unwrap();
    assert_eq!(result["hourly"][167]["time"], "2026-12-30T23:00+02:00");
    join.join().unwrap();
}

#[test]
fn read_only_lookup_recovers_once_within_its_deadline() {
    use std::time::{Duration, Instant};
    let (url, join) = serve(8, |i, _, req| {
        let body = req.json();
        if i >= 3 {
            assert_eq!(body["method"], "tools/call");
            assert_eq!(body["params"]["name"], "forecast");
            assert_eq!(
                body["params"]["arguments"]["case"],
                match i {
                    3 | 4 => "recover",
                    5 | 6 => "broken",
                    _ => "rejected",
                }
            );
        }
        match i {
            0 => reply(&req, init()),
            1 => (202, "X-Test: accepted".into(), String::new()),
            2 => reply(
                &req,
                json!({"tools":[{"name":"forecast","inputSchema":{"type":"object"}}]}),
            ),
            3 | 5 | 6 => (0, String::new(), String::new()),
            4 => reply(&req, json!({"content":[{"type":"text","text":"clear"}]})),
            _ => (403, "X-Test: rejected".into(), String::new()),
        }
    });
    let server = Server {
        url,
        ..Server::default()
    };
    let mut s = Session::connect(&Store::default(), "test", &server).unwrap();
    assert!(s
        .read_only_until("forecast", &json!({}), Instant::now())
        .is_err());
    let mut lookup = |case: &str| {
        s.read_only_until(
            "forecast",
            &json!({"case":case}),
            Instant::now() + Duration::from_secs(2),
        )
    };
    assert_eq!(lookup("recover").unwrap(), "clear");
    assert!(lookup("broken").unwrap_err().contains("connection failed"));
    assert_eq!(lookup("rejected").unwrap_err(), "MCP HTTP 403");
    join.join().unwrap();
}

#[test]
fn http_session_pagination_sse_allowlist_and_no_repeat_after_failure() {
    let (url, join) = serve(7, |i, _, req| {
        assert!(req.headers.contains("authorization: bearer test-only"));
        if i != 0 {
            assert!(req.headers.contains("mcp-session-id: test-session"));
            assert!(req.headers.contains("mcp-protocol-version: 2025-06-18"));
        }
        if i == 6 {
            assert!(req.headers.starts_with("delete "));
            return (204, "X-Test: done".into(), String::new());
        }
        let msg = req.json();
        assert_eq!(msg["jsonrpc"], "2.0");
        match i {
            0 => {
                assert_eq!(msg["method"], "initialize");
                let mut r = reply(&req, init());
                r.1.push_str("\r\nMcp-Session-Id: test-session");
                r
            }
            1 => {
                assert_eq!(msg["method"], "notifications/initialized");
                assert!(msg.get("id").is_none());
                (202, "X-Test: accepted".into(), String::new())
            }
            2 => reply(
                &req,
                json!({"tools":[{"name":"disabled","inputSchema":{"type":"object"}}],"nextCursor":"p2"}),
            ),
            3 => {
                assert_eq!(msg["params"]["cursor"], "p2");
                reply(
                    &req,
                    json!({"tools":[{"name":"echo.one","description":"Echo one value. Include a number.","inputSchema":{"type":"object"}}]}),
                )
            }
            4 => {
                assert_eq!(
                    msg["params"],
                    json!({"name":"echo.one","arguments":{"value":15}})
                );
                let r = reply(
                    &req,
                    json!({"structuredContent":{"runId":"r"},"content":[{"type":"image","data":"ignored"}]}),
                );
                (200,"Content-Type: text/event-stream; charset=utf-8".into(),
                 format!(": keepalive\r\n\r\ndata: \r\n\r\ndata: {{\"method\":\"notifications/progress\"}}\r\n\r\ndata: {}\r\n\r\n",r.2))
            }
            _ => (
                500,
                "Content-Type: text/plain".into(),
                "secret bearer test-only".into(),
            ),
        }
    });
    let server = Server {
        url,
        auth: Auth::Bearer("test-only".into()),
        allowed_tools: Some(["echo.one".into()].into()),
        ..Server::default()
    };
    let mut session = Session::connect(&Store::default(), "demo", &server).unwrap();
    assert_eq!(session.tools().len(), 1);
    assert_eq!(session.description(), "Echo one value");
    assert!(session.call("disabled", &json!({})).is_err());
    assert!(session.call("echo.one", &json!(null)).is_err());
    let (text, id) = session
        .call_tracked("echo.one", &json!({"value":15}))
        .unwrap();
    assert_eq!(id.as_deref(), Some("r"));
    assert!(!text.contains("ignored"));
    assert_eq!(
        session.call("echo.one", &json!({})).unwrap_err(),
        "MCP HTTP 500"
    );
    drop(session);
    join.join().unwrap();
}

#[test]
fn authorization_code_pkce_and_rotating_refresh_on_401() {
    use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine};
    use ring::digest::{digest, SHA256};
    let (tx, rx) = std::sync::mpsc::channel();
    let (url, join) = serve(10, move |i, base, req| {
        let endpoint = format!("{base}/mcp");
        match i {
            0 => (
                401,
                format!(
                    "WWW-Authenticate: Bearer resource_metadata=\"{base}/prm\", scope=\"read\""
                ),
                String::new(),
            ),
            1 => {
                assert!(req.headers.starts_with("get /prm "));
                json_reply(json!({"resource":endpoint,"authorization_servers":[base]}))
            }
            2 => json_reply(
                json!({"issuer":base,"authorization_endpoint":format!("{base}/auth"),
                "token_endpoint":format!("{base}/token"),"registration_endpoint":format!("{base}/register"),
                "code_challenge_methods_supported":["S256"]}),
            ),
            3 => {
                assert_eq!(req.json()["token_endpoint_auth_method"], "none");
                json_reply(json!({"client_id":"test-app"}))
            }
            4 => {
                assert_eq!(req.form("grant_type"), "authorization_code");
                assert_eq!(req.form("resource"), endpoint);
                assert_eq!(req.form("client_id"), "test-app");
                assert_eq!(req.form("code"), "ok");
                assert_eq!(
                    rx.recv().unwrap(),
                    URL_SAFE_NO_PAD.encode(digest(&SHA256, req.form("code_verifier").as_bytes()))
                );
                json_reply(
                    json!({"access_token":"token1","refresh_token":"rotate1","token_type":"Bearer"}),
                )
            }
            5 => {
                assert!(req.headers.contains("authorization: bearer token1"));
                (401, "Content-Type: text/plain".into(), String::new())
            }
            6 => {
                assert_eq!(req.form("grant_type"), "refresh_token");
                assert_eq!(req.form("refresh_token"), "rotate1");
                assert_eq!(req.form("resource"), endpoint);
                json_reply(
                    json!({"access_token":"token2","refresh_token":"rotate2","token_type":"Bearer"}),
                )
            }
            7 => {
                assert!(req.headers.contains("authorization: bearer token2"));
                reply(&req, init())
            }
            8 => (202, "X-Test: accepted".into(), String::new()),
            _ => reply(&req, json!({"tools":[]})),
        }
    });
    let dir = tempfile::tempdir().unwrap();
    let store = Store(dir.path().join("mcp.json"));
    let mut s = Server {
        url: format!("{url}/mcp"),
        ..Server::default()
    };
    let login = oauth::Login::start(&s, None, oauth::REDIRECT, None).unwrap();
    let query = |key: &str| {
        login
            .authorization_url
            .query_pairs()
            .find(|(k, _)| k == key)
            .unwrap()
            .1
            .into_owned()
    };
    assert_eq!(query("scope"), "read");
    tx.send(query("code_challenge")).unwrap();
    let mut redirect = Url::parse(oauth::REDIRECT).unwrap();
    redirect.query_pairs_mut().extend_pairs([
        ("state", query("state").as_str()),
        ("code", "ok"),
        ("iss", &url),
    ]);
    s.auth = Auth::OAuth(Some(login.finish(redirect.as_str()).unwrap()));
    store
        .edit(|cfg| {
            cfg.servers.insert("test".into(), s.clone());
            Ok(())
        })
        .unwrap();
    Session::connect(&store, "test", &s).unwrap();
    let file = std::fs::read_to_string(&store.0).unwrap();
    assert!(file.contains("rotate2") && !file.contains("rotate1"));
    assert_eq!(
        std::fs::metadata(&store.0).unwrap().permissions().mode() & 0o777,
        0o600
    );
    let mut saved = store.read().unwrap().servers.remove("test").unwrap();
    assert!(s != saved && s.same_settings(&saved));
    saved.auth = Auth::OAuth(None);
    assert!(!s.same_settings(&saved));
    join.join().unwrap();
}

#[test]
fn t3_stream_filters_and_resumes_from_heartbeat() {
    let (url, join) = serve(3, |i, _, req| {
        assert!(req.headers.contains("mcp-name: thread.run_settled"));
        assert!(req.headers.contains("mcp-method: events/stream"));
        assert!(req.headers.contains("mcp-protocol-version: 2026-07-28"));
        let args = &req.json()["params"];
        assert_eq!(args["arguments"]["projectIds"], json!(["abc"]));
        assert_eq!(
            args["cursor"],
            if i < 2 { Value::Null } else { json!("next") }
        );
        if i == 0 {
            return (0, String::new(), String::new());
        }
        let event = |kind: &str, project: &str, cursor: &str| {
            let data = json!({"jsonrpc":"2.0","method":format!("notifications/events/{kind}"),
                "params":{"_meta":{"io.modelcontextprotocol/subscriptionId":1},"cursor":cursor,
                    "name":"thread.run_settled","data":{"type":"thread.run_settled","projectId":project,
                    "runId":"run1","outcome":"completed"}}});
            format!("data: {data}\n\n")
        };
        let mut body = event("active", "", "active");
        if i == 1 {
            body += &event("event", "different", "event");
            body += &event("heartbeat", "", "next");
        } else {
            body += &event("event", "abc", "done");
        }
        (200, "Content-Type: text/event-stream".into(), body)
    });
    let s = Server {
        url,
        wake: Wake::Project("abc".into()),
        ..Server::default()
    };
    let mut cursor = None;
    let store = Store::default();
    assert!(follow(&store, "test", &s, &mut cursor, |e| {
        assert!(e.is_none());
        true
    })
    .is_err());
    let mut received = None;
    follow(&store, "test", &s, &mut cursor, |e| {
        received = e;
        received.is_none()
    })
    .unwrap();
    assert_eq!(received.unwrap().outcome, Outcome::Completed);
    assert_eq!(cursor.as_deref(), Some("done"));
    join.join().unwrap();
}

fn read_catalog(req: &Request) -> Reply {
    reply(
        req,
        json!({"tools":[
            {"name":"lookup","inputSchema":{"type":"object"}},
            {"name":"submit","inputSchema":{"type":"object"},"annotations":{"readOnlyHint":true}}
        ]}),
    )
}

#[test]
fn retry_policy_is_local_and_shared_by_cli_voice_and_data_calls() {
    use std::time::{Duration, Instant};
    let (url, join) = serve(15, |i, _, req| {
        if i >= 3 {
            let params = &req.json()["params"];
            assert_eq!(
                params["name"],
                if i == 11 || i == 12 {
                    "submit"
                } else {
                    "lookup"
                }
            );
            assert_eq!(
                params["arguments"]["case"],
                match i {
                    3 | 4 => "gateway",
                    5 | 6 => "body",
                    7 | 8 => "service",
                    9 => "miss",
                    10 => "limited",
                    11 => "write",
                    12 => "untrusted",
                    _ => "always_down",
                }
            );
        }
        match i {
            0 => reply(&req, init()),
            1 => (202, "X-Test: accepted".into(), String::new()),
            2 => read_catalog(&req),
            3 | 11 | 13 | 14 => (503, "X-Test: unavailable".into(), String::new()),
            5 => (200, "Content-Type: application/json".into(), "{".into()),
            7 | 9 | 12 => reply(
                &req,
                json!({"isError":true,"structuredContent":{
                "error":{"data":{"retryable":i != 9,"reason":"no_results"}}}}),
            ),
            10 => (503, "Retry-After: 30".into(), String::new()),
            _ => reply(&req, json!({"structuredContent":{"ok":true}})),
        }
    });
    let server = Server {
        url,
        read_only_tools: ["lookup".into()].into(),
        ..Server::default()
    };
    let mut s = Session::connect(&Store::default(), "directory", &server).unwrap();
    let ok = json!({"ok":true}).to_string();
    assert_eq!(s.call("lookup", &json!({"case":"gateway"})).unwrap(), ok);
    assert_eq!(
        s.call_tracked("lookup", &json!({"case":"body"})).unwrap().0,
        ok
    );
    let deadline = Instant::now() + Duration::from_secs(3);
    assert_eq!(
        s.call_data_until("lookup", &json!({"case":"service"}), deadline)
            .unwrap(),
        ok
    );
    assert!(
        matches!(s.call_data_until("lookup", &json!({"case":"miss"}), deadline),
        Err(ls_mcp::DataError::Tool(v)) if v["error"]["data"]["reason"] == "no_results")
    );
    assert!(s.call("lookup", &json!({"case":"limited"})).is_err());
    assert!(s.call_tracked("submit", &json!({"case":"write"})).is_err());
    assert!(s.call("submit", &json!({"case":"untrusted"})).is_err());
    assert_eq!(
        s.call("lookup", &json!({"case":"always_down"}))
            .unwrap_err(),
        "MCP HTTP 503"
    );
    join.join().unwrap();
}

#[test]
fn stalled_read_reserves_time_for_one_replay_but_stalled_write_is_not_replayed() {
    use std::time::{Duration, Instant};
    let (url, join) = serve(7, |i, _, req| match i {
        0 => reply(&req, init()),
        1 => (202, "X-Test: accepted".into(), String::new()),
        2 => read_catalog(&req),
        3 | 5 => {
            assert_eq!(
                req.json()["params"]["name"],
                if i == 3 { "lookup" } else { "submit" }
            );
            thread::sleep(Duration::from_millis(330));
            (0, String::new(), String::new())
        }
        _ => {
            assert_eq!(req.json()["params"]["name"], "lookup");
            assert_eq!(
                req.json()["params"]["arguments"]["n"],
                if i == 4 { 1 } else { 2 }
            );
            reply(&req, json!({"structuredContent":{"ok":true}}))
        }
    });
    let server = Server {
        url,
        read_only_tools: ["lookup".into()].into(),
        ..Server::default()
    };
    let mut s = Session::connect(&Store::default(), "directory", &server).unwrap();
    let start = Instant::now();
    let end = start + Duration::from_millis(500);
    assert!(s.call_data_until("lookup", &json!({"n":1}), end).is_ok());
    assert!(start.elapsed() < Duration::from_millis(500));
    let end = Instant::now() + Duration::from_millis(200);
    assert!(s.call_tracked_until("submit", &json!({}), end).is_err());
    assert!(s.call("lookup", &json!({"n":2})).is_ok());
    join.join().unwrap();
}

#[test]
fn expired_session_renegotiates_and_rechecks_the_catalog_before_replay() {
    for removed in [false, true] {
        let (url, join) = serve(if removed { 7 } else { 8 }, move |i, _, req| match i {
            0 => {
                let mut r = reply(&req, init());
                r.1.push_str("\r\nMcp-Session-Id: old");
                r
            }
            1 | 5 => (202, "X-Test: accepted".into(), String::new()),
            2 => read_catalog(&req),
            3 => {
                assert!(req.headers.contains("mcp-session-id: old"));
                (404, "X-Test: expired".into(), String::new())
            }
            4 => reply(&req, init()),
            6 if removed => reply(&req, json!({"tools":[]})),
            6 => read_catalog(&req),
            _ => {
                assert!(!req.headers.contains("mcp-session-id: old"));
                reply(&req, json!({"structuredContent":{"ok":true}}))
            }
        });
        let server = Server {
            url,
            read_only_tools: ["lookup".into()].into(),
            ..Server::default()
        };
        let mut s = Session::connect(&Store::default(), "directory", &server).unwrap();
        let reply = s.call("lookup", &json!({}));
        if removed {
            assert_eq!(reply.unwrap_err(), "unknown or disallowed MCP tool");
        } else {
            assert!(reply.is_ok());
        }
        join.join().unwrap();
    }
}

#[test]
fn an_idle_client_refreshes_a_rotated_grant_that_expired_too() {
    let (url, join) = serve(4, |i, _, req| match i {
        0 => {
            assert_eq!(req.form("refresh_token"), "rotate1");
            json_reply(json!({"access_token":"token2","refresh_token":"rotate2",
                "token_type":"Bearer","expires_in":3600}))
        }
        1 => {
            assert!(req.headers.contains("authorization: bearer token2"));
            reply(&req, init())
        }
        2 => (202, "X-Test: accepted".into(), String::new()),
        _ => reply(&req, json!({"tools":[]})),
    });
    let server = |n: u8| Server {
        url: format!("{url}/mcp"),
        auth: serde_json::from_value(json!({"o_auth":{
            "resource":format!("{url}/mcp"), "client_id":"test-app",
            "token_endpoint":format!("{url}/token"), "access_token":format!("token{n}"),
            "refresh_token":format!("rotate{n}"), "expires_at":n}}))
        .unwrap(),
        ..Server::default()
    };
    let dir = tempfile::tempdir().unwrap();
    let store = Store(dir.path().join("mcp.json"));
    store
        .edit(|cfg| {
            cfg.servers.insert("test".into(), server(1));
            Ok(())
        })
        .unwrap();
    Session::connect(&store, "test", &server(0)).unwrap();
    join.join().unwrap();
}
