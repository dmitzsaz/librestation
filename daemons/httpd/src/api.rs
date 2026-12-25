//! Routes. Almost every one is a call to a daemon; errors keep the daemon's code and message.
use crate::{
    name::Name,
    settings,
    state::{Patch, Station},
    system,
};
use axum::{
    body::Body,
    extract::{
        rejection::JsonRejection,
        ws::{Message, WebSocket, WebSocketUpgrade},
        ConnectInfo, DefaultBodyLimit, FromRequest, Path, Query, Request, State,
    },
    http::{header, uri::Authority, HeaderMap, StatusCode},
    middleware::{self, Next},
    response::{IntoResponse, Response},
    routing::{delete, get, post, put},
    Json, Router,
};
use ls_ipc::{RpcError, RpcResult};
use ls_wifi::{Op, Secret, Wpa};
use serde::Deserialize;
use serde_json::{json, Map, Value};
use std::future::Future;
use std::net::{IpAddr, SocketAddr};
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::broadcast::{self, error::RecvError};
use tokio::time::Instant;

pub struct App {
    pub station: Station,
    pub id: String,
    pub name: Arc<Name>,
}

type Ctx = State<Arc<App>>;

pub fn router(app: Arc<App>) -> Router {
    let v1 = Router::new()
        .route("/info", get(info))
        .route(
            "/name",
            put(|State(app): Ctx, b: In<Rename>| blocking(move || app.name.set(&b.0.name))),
        )
        .route(
            "/state",
            get(|State(app): Ctx| async move { Json(app.station.snapshot()) }),
        )
        .route("/events", get(events))
        .route("/frames", get(frames))
        .route("/volume", put(volume))
        .route(
            "/room-correction",
            get(|app: Ctx| rpc(app, "mediad", "room.get", Value::Null)).put(
                |app: Ctx, In(b): In<ls_ipc::room::Switch>| {
                    rpc(app, "mediad", "room.set", json!({"enabled":b.enabled}))
                },
            ),
        )
        .route(
            "/volume/step",
            post(|app: Ctx, b: In| rpc(app, "maind", "volume.step", b.0)),
        )
        .route(
            "/dnd",
            put(|app: Ctx, b: In| rpc(app, "maind", "dnd.set", b.0)),
        )
        .route("/brightness", put(brightness))
        .route(
            "/ambient",
            put(|app: Ctx, b: In| rpc(app, "ambilightd", "ambient.set", b.0)),
        )
        .route(
            "/ring",
            put(|app: Ctx, b: In| rpc(app, "maind", "ring.music", b.0)),
        )
        .route(
            "/media",
            post(|app: Ctx, b: In| rpc(app, "mediad", "media.command", b.0)),
        )
        .route("/music/{method}", post(music))
        .route(
            "/timers",
            get(|app: Ctx| rpc(app, "maind", "timer.list", Value::Null))
                .post(|app: Ctx, b: In| rpc(app, "maind", "timer.start", b.0)),
        )
        .route(
            "/timers/dismiss",
            post(|app: Ctx| rpc(app, "maind", "timer.dismiss", Value::Null)),
        )
        .route(
            "/timers/{id}",
            delete(|app: Ctx, id: Path<u64>| {
                rpc(app, "maind", "timer.cancel", json!({ "id": id.0 }))
            }),
        )
        .route(
            "/alarms",
            get(|app: Ctx| rpc(app, "maind", "alarm.list", Value::Null)).post(alarm_new),
        )
        .route(
            "/alarms/dismiss",
            post(|app: Ctx| rpc(app, "maind", "alarm.dismiss", Value::Null)),
        )
        .route(
            "/alarms/{id}",
            delete(|app: Ctx, id: Path<u64>| {
                rpc(app, "maind", "alarm.delete", json!({ "id": id.0 }))
            })
            .patch(alarm_change),
        )
        .route(
            "/assistant",
            get(|app: Ctx| rpc(app, "llmd", "assistant.status", Value::Null)),
        )
        .route(
            "/assistant/activate",
            post(|app: Ctx| rpc(app, "llmd", "assistant.activate", Value::Null)),
        )
        .route(
            "/assistant/cancel",
            post(|app: Ctx| rpc(app, "llmd", "assistant.cancel", Value::Null)),
        )
        .route(
            "/tidal",
            get(|app: Ctx| rpc(app, "tidal", "tidal.status", Value::Null))
                .patch(|app: Ctx, b: In| rpc(app, "tidal", "tidal.set", b.0)),
        )
        .route("/wifi", get(|| blocking(wifi_status)))
        .route("/wifi/scan", post(|| blocking(wifi_scan)))
        .route(
            "/wifi/networks",
            put(|b: In<Join>| blocking(move || wifi_join(b.0))),
        )
        .route(
            "/wifi/networks/{ssid}",
            delete(|ssid: Path<String>| blocking(move || wifi_forget(&ssid.0))),
        )
        .route(
            "/usb",
            get(|| blocking(system::usb))
                .put(|b: In<Usb>| blocking(move || system::usb_set(b.0.host))),
        )
        .route("/mcp", get(mcp))
        .route(
            "/timezones",
            get(|app: Ctx| rpc(app, "maind", "timezones.list", Value::Null)),
        )
        .route(
            "/mcp/{name}",
            put(|name: Path<String>, b: In<Enabled>| {
                blocking(move || system::mcp_enable(&name.0, b.0.enabled))
            }),
        )
        .route(
            "/settings",
            get(|State(app): Ctx| blocking(move || Ok(settings::get(&app.station)))).patch(
                |State(app): Ctx, b: In<Map<String, Value>>| {
                    blocking(move || settings::patch(&app.station, &b.0))
                },
            ),
        );
    Router::new()
        .nest("/api/v1", v1)
        .fallback(|| async {
            fail(
                StatusCode::NOT_FOUND,
                RpcError::new(RpcError::NO_METHOD, "no such path"),
            )
        })
        .method_not_allowed_fallback(|| async {
            fail(
                StatusCode::METHOD_NOT_ALLOWED,
                RpcError::new(RpcError::NO_METHOD, "wrong HTTP method"),
            )
        })
        .layer(DefaultBodyLimit::max(64 * 1024))
        .layer(middleware::from_fn(local_only))
        .with_state(app)
}

// --- who may ask ---

/// The home network, a VPN into it, or the station itself (the Bluetooth tunnel).
fn is_local(ip: IpAddr) -> bool {
    match ip.to_canonical() {
        IpAddr::V4(ip) => {
            let cgnat = ip.octets()[0] == 100 && ip.octets()[1] & 0xc0 == 64; // Tailscale
            ip.is_private() || ip.is_loopback() || ip.is_link_local() || cgnat
        }
        IpAddr::V6(ip) => ip.is_loopback() || ip.is_unique_local() || ip.is_unicast_link_local(),
    }
}

/// A browser on the network must not become a way in for web pages. DNS rebinding makes a public
/// name point here, so only addresses and local names are served; any other cross-site request
/// carries an `Origin` that differs from the address it was sent to.
fn is_direct(headers: &HeaderMap) -> bool {
    let Some(host) = headers.get(header::HOST).and_then(|h| h.to_str().ok()) else {
        return false;
    };
    let Ok(authority) = host.parse::<Authority>() else {
        return false;
    };
    let name = authority
        .host()
        .trim_matches(['[', ']'])
        .trim_end_matches('.');
    let name = name.to_ascii_lowercase();
    let known = name.parse::<IpAddr>().is_ok() || name == "localhost" || name.ends_with(".local");
    let same_origin = headers.get_all(header::ORIGIN).iter().all(|origin| {
        origin
            .to_str()
            .ok()
            .and_then(|o| o.strip_prefix("http://"))
            .is_some_and(|o| o.eq_ignore_ascii_case(host))
    });
    known && same_origin
}

async fn local_only(
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    request: Request,
    next: Next,
) -> Response {
    if is_local(peer.ip()) && is_direct(request.headers()) {
        next.run(request).await
    } else {
        log::warn!("refused {} from {}", request.uri().path(), peer.ip());
        fail(
            StatusCode::FORBIDDEN,
            RpcError::refused("local network only"),
        )
    }
}

// --- plumbing ---

/// JSON request body.
struct In<T = Value>(T);

impl<S: Send + Sync, T> FromRequest<S> for In<T>
where
    Json<T>: FromRequest<S, Rejection = JsonRejection>,
{
    type Rejection = Response;
    async fn from_request(req: Request<Body>, s: &S) -> Result<Self, Response> {
        match Json::from_request(req, s).await {
            Ok(Json(v)) => Ok(In(v)),
            Err(e) => Err(fail(e.status(), RpcError::bad_params(e.body_text()))),
        }
    }
}

fn fail(status: StatusCode, e: RpcError) -> Response {
    (status, Json(json!({ "error": e }))).into_response()
}

fn answer(r: RpcResult) -> Response {
    let e = match r {
        Ok(v) => return Json(v).into_response(),
        Err(e) => e,
    };
    let status = match e.code {
        RpcError::BAD_PARAMS => StatusCode::BAD_REQUEST,
        RpcError::NO_METHOD => StatusCode::NOT_IMPLEMENTED,
        RpcError::REFUSED | RpcError::DISABLED => StatusCode::CONFLICT,
        RpcError::PROVIDER => StatusCode::BAD_GATEWAY,
        ls_ipc::codes::DISCONNECTED => StatusCode::SERVICE_UNAVAILABLE,
        ls_ipc::codes::TIMEOUT => StatusCode::GATEWAY_TIMEOUT,
        _ => StatusCode::INTERNAL_SERVER_ERROR,
    };
    fail(status, e)
}

async fn blocking(f: impl FnOnce() -> RpcResult + Send + 'static) -> Response {
    answer(
        tokio::task::spawn_blocking(f)
            .await
            .unwrap_or_else(|e| Err(RpcError::new(RpcError::INTERNAL, e.to_string()))),
    )
}

async fn rpc(
    State(app): Ctx,
    svc: &'static str,
    method: impl AsRef<str> + Send + 'static,
    params: Value,
) -> Response {
    blocking(move || app.station.call(svc, method.as_ref(), params)).await
}

// --- station ---

async fn info(State(app): Ctx) -> Response {
    blocking(move || {
        let mut v = system::info();
        v["id"] = json!(app.id);
        v["name"] = json!(app.name.get());
        v["api"] = json!(1);
        v["services"] = app.station.services();
        Ok(v)
    })
    .await
}

#[derive(Deserialize)]
struct Rename {
    name: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Volume {
    level: Option<u8>,
    muted: Option<bool>,
}

async fn volume(app: Ctx, In(v): In<Volume>) -> Response {
    match (v.level, v.muted) {
        (Some(level), muted) => {
            rpc(
                app,
                "maind",
                "volume.set",
                json!({ "level": level, "muted": muted }),
            )
            .await
        }
        (None, Some(muted)) => rpc(app, "maind", "volume.mute", json!({ "muted": muted })).await,
        (None, None) => answer(Err(RpcError::bad_params("level or muted required"))),
    }
}

/// `{"level": 0..255}`, or `null` for automatic.
async fn brightness(State(app): Ctx, In(v): In) -> Response {
    blocking(move || {
        app.station.call("maind", "brightness.set", v)?;
        // Switching to automatic at the same level announces nothing.
        app.station.refresh("brightness");
        app.station.call("maind", "brightness.get", Value::Null)
    })
    .await
}

const MUSIC: &[&str] = &[
    "providers",
    "search",
    "get",
    "list",
    "play",
    "enqueue",
    "queue",
    "like",
];

async fn music(app: Ctx, Path(method): Path<String>, In(mut params): In) -> Response {
    // Keep the original HTTP paths, but use the same RPC as /media.
    if ls_media::TRANSPORT.contains(&method.as_str()) {
        if !params.is_null() && !params.is_object() {
            return answer(Err(RpcError::bad_params("expected an object")));
        }
        params["cmd"] = method.into();
        return rpc(app, "mediad", "media.command", params).await;
    }
    if !MUSIC.contains(&method.as_str()) {
        return fail(StatusCode::NOT_FOUND, RpcError::no_method(&method));
    }
    rpc(app, "mediad", format!("music.{method}"), params).await
}

async fn alarm_new(app: Ctx, In(mut alarm): In<Map<String, Value>>) -> Response {
    alarm.remove("id");
    rpc(app, "maind", "alarm.set", alarm.into()).await
}

/// Changes only the fields given.
async fn alarm_change(
    app: Ctx,
    Path(id): Path<u64>,
    In(mut alarm): In<Map<String, Value>>,
) -> Response {
    alarm.insert("id".into(), id.into());
    rpc(app, "maind", "alarm.set", alarm.into()).await
}

#[derive(Deserialize)]
struct Usb {
    host: bool,
}

#[derive(Deserialize)]
struct Enabled {
    enabled: bool,
}

/// Saved servers, and what llmd sees of the enabled ones.
async fn mcp(State(app): Ctx) -> Response {
    blocking(move || {
        Ok(json!({
            "servers": system::mcp_list()?,
            "live": app.station.call("llmd", "mcp.status", Value::Null).ok(),
        }))
    })
    .await
}

// --- Wi-Fi ---

fn wifi<T>(write: bool, f: impl FnOnce(&Wpa) -> ls_wifi::Result<T>) -> Result<T, RpcError> {
    Wpa::open(write, Duration::from_secs(15))
        .and_then(|w| f(&w))
        .map_err(|e| match e.downcast_ref::<std::io::Error>() {
            Some(io) if io.kind() == std::io::ErrorKind::AddrInUse => {
                RpcError::refused("Wi-Fi settings are being changed by someone else")
            }
            _ => RpcError::refused(e.to_string()),
        })
}

fn wifi_status() -> RpcResult {
    wifi(false, |w| {
        Ok(json!({ "status": w.status()?, "networks": w.networks()? }))
    })
}

fn wifi_scan() -> RpcResult {
    wifi(false, |w| Ok(json!({ "access_points": w.scan()? })))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Join {
    ssid: String,
    password: Option<String>,
    /// A new network without a password must say so.
    #[serde(default)]
    open: bool,
    /// Switch to it now; otherwise it is only saved.
    #[serde(default)]
    connect: bool,
}

fn wifi_join(j: Join) -> RpcResult {
    let op = if j.connect { Op::Connect } else { Op::Save };
    let ask = || Err("password required (or \"open\": true)".into());
    let secret = match (j.password, j.open) {
        (Some(_), true) => return Err(RpcError::bad_params("an open network has no password")),
        (Some(p), false) => Secret::Given(Some(p)),
        (None, true) => Secret::Given(None),
        (None, false) => Secret::Ask(&ask), // fine for a saved network
    };
    let done = wifi(true, |w| w.edit(op, &j.ssid, secret))?;
    Ok(json!({ "result": format!("{done:?}").to_lowercase() }))
}

fn wifi_forget(ssid: &str) -> RpcResult {
    wifi(true, |w| w.edit(Op::Forget, ssid, Secret::Given(None)))?;
    Ok(json!({ "result": "forgotten" }))
}

// --- live state ---

async fn events(ws: WebSocketUpgrade, State(app): Ctx) -> Response {
    ws.max_message_size(4096)
        .on_upgrade(move |socket| async move {
            // An error is a client that went away.
            let _ = push(socket, Live::start(app)).await;
        })
}

#[derive(Deserialize)]
struct Pace {
    /// At most one message in so many ms.
    #[serde(default)]
    every: u64,
}

async fn frames(ws: WebSocketUpgrade, State(app): Ctx, Query(pace): Query<Pace>) -> Response {
    let every = Duration::from_millis(pace.every.min(1000));
    ws.max_message_size(4096)
        .on_upgrade(move |socket| async move {
            let _ = push(socket, Leds::start(app, every)).await;
        })
}

/// Something to send as it happens.
trait Feed {
    /// The next message, or `None` at the end. Loses nothing when dropped halfway.
    fn next(&mut self) -> impl Future<Output = Option<String>> + Send;
}

/// The whole state first, then `{"type":"patch","key","value"}` for every part that changes.
struct Live(Arc<App>, broadcast::Receiver<Patch>);

impl Live {
    fn start(app: Arc<App>) -> (Option<String>, Live) {
        let (state, rx) = app.station.subscribe();
        (Some(hello(&app, state)), Live(app, rx))
    }
}

fn hello(app: &App, state: Value) -> String {
    json!({ "type": "state", "id": app.id, "name": state["name"], "state": state }).to_string()
}

impl Feed for Live {
    async fn next(&mut self) -> Option<String> {
        match self.1.recv().await {
            Ok((key, value)) => {
                Some(json!({ "type": "patch", "key": key, "value": value }).to_string())
            }
            Err(RecvError::Lagged(_)) => {
                let (state, rx) = self.0.station.subscribe();
                self.1 = rx;
                Some(hello(&self.0, state))
            }
            Err(RecvError::Closed) => None,
        }
    }
}

/// What the LEDs show: the whole picture first, then the parts that change. A client that wants
/// fewer messages gets the whole picture each time.
struct Leds {
    app: Arc<App>,
    changes: broadcast::Receiver<String>,
    every: Duration,
    sent: Instant,
    /// Changes were left out since then.
    behind: bool,
}

impl Leds {
    fn start(app: Arc<App>, every: Duration) -> (Option<String>, Leds) {
        let (picture, changes) = app.station.watch_frames();
        let leds = Leds {
            app,
            changes,
            every,
            sent: Instant::now(),
            behind: false,
        };
        (picture, leds)
    }
}

impl Feed for Leds {
    async fn next(&mut self) -> Option<String> {
        loop {
            if self.behind {
                tokio::time::sleep_until(self.sent + self.every).await;
                let (picture, changes) = self.app.station.watch_frames();
                self.changes = changes;
                self.behind = false;
                self.sent = Instant::now();
                if picture.is_some() {
                    return picture;
                }
            }
            match self.changes.recv().await {
                Ok(frame) if self.every.is_zero() => return Some(frame),
                Ok(_) | Err(RecvError::Lagged(_)) => self.behind = true,
                Err(RecvError::Closed) => return None,
            }
        }
    }
}

/// Sends `first` and whatever the feed has until either side ends or the client is gone.
async fn push(
    mut ws: WebSocket,
    (first, mut feed): (Option<String>, impl Feed),
) -> Result<(), axum::Error> {
    const PATIENCE: Duration = Duration::from_secs(15);
    let gone = |_| axum::Error::new(std::io::Error::from(std::io::ErrorKind::TimedOut));
    if let Some(text) = first {
        ws.send(Message::Text(text.into())).await?;
    }
    // Finds dead clients (a phone that left the network); answers keep idle NATs open.
    let mut ping = tokio::time::interval(PATIENCE);
    let mut heard = true;
    loop {
        let out = tokio::select! {
            text = feed.next() => match text {
                Some(text) => Message::Text(text.into()),
                None => return Ok(()),
            },
            _ = ping.tick() => {
                if !std::mem::take(&mut heard) {
                    return Ok(());
                }
                Message::Ping(Default::default())
            }
            incoming = ws.recv() => {
                heard = true;
                match incoming {
                    Some(Ok(Message::Close(_))) | None => return Ok(()),
                    Some(Ok(_)) => continue,
                    Some(Err(e)) => return Err(e),
                }
            }
        };
        tokio::time::timeout(PATIENCE, ws.send(out))
            .await
            .map_err(gone)??;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::http::HeaderValue;

    #[test]
    fn only_the_local_network() {
        for ip in [
            "10.2.0.5",
            "192.168.1.2",
            "100.75.1.1",
            "127.0.0.1",
            "169.254.3.4",
            "::1",
            "fd00::1",
            "::ffff:10.0.0.1",
        ] {
            assert!(is_local(ip.parse().unwrap()), "{ip}");
        }
        for ip in ["8.8.8.8", "100.128.0.1", "2a00::1", "::ffff:1.1.1.1"] {
            assert!(!is_local(ip.parse().unwrap()), "{ip}");
        }
    }

    #[test]
    fn web_pages_are_refused() {
        let direct = |host: &str, origin: Option<&str>| {
            let mut h = HeaderMap::new();
            h.insert(header::HOST, HeaderValue::from_str(host).unwrap());
            if let Some(o) = origin {
                h.insert(header::ORIGIN, HeaderValue::from_str(o).unwrap());
            }
            is_direct(&h)
        };
        assert!(direct("192.168.1.50:8484", None));
        assert!(direct("librestation-a1b2c3.local.:8484", None));
        assert!(direct("[fd00::1]:8484", None));
        // React Native's WebSocket sends the address it connects to.
        assert!(direct(
            "192.168.1.50:8484",
            Some("http://192.168.1.50:8484")
        ));
        assert!(!direct("192.168.1.50:8484", Some("http://evil.example")));
        assert!(!direct("192.168.1.50:8484", Some("null")));
        assert!(!direct(
            "evil.example:8484",
            Some("http://evil.example:8484")
        ));
        assert!(!is_direct(&HeaderMap::new()));
    }
}
