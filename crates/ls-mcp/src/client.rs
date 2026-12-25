use super::{agent, transport, Auth, Result, Server, Store, Wake};
use serde::Serialize;
use serde_json::{json, Value};
use std::collections::HashSet;
use std::io::{BufRead, BufReader};
use std::time::{Duration, Instant};
use ureq::http::Response;

const VERSION: &str = "2025-11-25";
const EVENTS_VERSION: &str = "2026-07-28";
const SETTLED: &str = "thread.run_settled";
const BODY_LIMIT: u64 = 2 << 20;
const VOICE_LIMIT: usize = 12000;
const ACCEPT: &str = "application/json, text/event-stream";
const BAD_REPLY: &str = "invalid or oversized MCP response";
const SETUP_RETRIES: u8 = 2;

/// Keep structured tool failures separate from transport failures. Tool data
/// can contain private arguments and must not be logged.
#[derive(Debug)]
pub enum DataError {
    Call(String),
    Tool(Value),
}

struct RpcError {
    message: String,
    retry: Option<&'static str>,
}

impl RpcError {
    fn temporary(reason: &'static str, message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            retry: Some(reason),
        }
    }
}

impl From<String> for RpcError {
    fn from(message: String) -> Self {
        Self {
            message,
            retry: None,
        }
    }
}

impl From<&str> for RpcError {
    fn from(s: &str) -> Self {
        s.to_owned().into()
    }
}

impl From<RpcError> for String {
    fn from(e: RpcError) -> Self {
        e.message
    }
}

type RpcResult<T> = std::result::Result<T, RpcError>;

fn retry_reason(result: &RpcResult<Value>) -> Option<&'static str> {
    match result {
        Err(e) => e.retry,
        Ok(v)
            if v["isError"] == true
                && v["structuredContent"]["error"]["data"]["retryable"] == true =>
        {
            Some("tool")
        }
        _ => None,
    }
}

#[derive(Clone, Serialize)]
pub struct Tool {
    pub name: String,
    pub description: String,
    #[serde(rename = "inputSchema")]
    pub schema: Value,
}

// Keep server-provided text on one line and bound it before it enters the
// voice context. Never serialize the entire initialize reply or client config.
fn snippet(text: &str, limit: usize) -> String {
    text.split_whitespace()
        .flat_map(|word| word.chars().chain(std::iter::once(' ')))
        .filter(|c| !c.is_control())
        .take(limit)
        .collect::<String>()
        .trim_end()
        .to_owned()
}

#[derive(Default)]
struct ServerInfo {
    title: String,
    description: String,
}

impl ServerInfo {
    fn from_init(init: &Value, configured: &str) -> Self {
        let info = &init["serverInfo"];
        let title = [info["title"].as_str(), info["name"].as_str()]
            .into_iter()
            .flatten()
            .map(|s| snippet(s, 100))
            .find(|s| !s.is_empty())
            .unwrap_or_default();
        let description = [
            Some(configured),
            info["description"].as_str(),
            init["instructions"].as_str(),
        ]
        .into_iter()
        .flatten()
        .map(|s| snippet(s, 512))
        .find(|s| !s.is_empty())
        .unwrap_or_default();
        Self { title, description }
    }

    fn describe(&self, tools: &[Tool]) -> String {
        let description = if self.description.is_empty() {
            tools
                .iter()
                .take(6)
                .map(|t| {
                    let summary = t.description.split(". ").next().unwrap_or_default().trim();
                    if summary.is_empty() || summary.chars().count() > 80 {
                        snippet(&t.name, 80)
                    } else {
                        snippet(summary, 80)
                    }
                })
                .collect::<Vec<_>>()
                .join("; ")
        } else {
            self.description.clone()
        };
        match (self.title.is_empty(), description.is_empty()) {
            (true, _) => description,
            (_, true) => self.title.clone(),
            _ => format!("{} — {description}", self.title),
        }
    }
}

#[derive(Clone, Copy, PartialEq, Debug, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Outcome {
    Completed,
    Failed,
    Interrupted,
    Cancelled,
}

pub struct Completion {
    pub run_id: String,
    pub outcome: Outcome,
}

impl Wake {
    // The thread.run_settled extension also returns run IDs on reads.
    // Only track calls that actually start a run on this speaker's behalf.
    pub fn tracks_launch(&self, tool: &str) -> bool {
        *self == Self::Own
            && matches!(
                tool,
                "t3_thread_launch" | "t3_thread_send" | "t3_thread_send_attachments"
            )
    }
}

pub struct Session {
    store: Store,
    name: String,
    server: Server,
    http: ureq::Agent,
    session_id: Option<String>,
    version: Option<String>,
    next_id: u64,
    info: ServerInfo,
    tools: Vec<Tool>,
    expired: bool,
}

impl Session {
    fn new(store: &Store, name: &str, server: &Server) -> Result<Self> {
        server.validate(name)?;
        if !server.available() {
            return Err("server disabled or OAuth login required".into());
        }
        Ok(Self {
            store: store.clone(),
            name: name.into(),
            server: server.clone(),
            http: agent(server.timeout()),
            session_id: None,
            version: None,
            next_id: 1,
            info: ServerInfo::default(),
            tools: Vec::new(),
            expired: false,
        })
    }

    pub fn connect(store: &Store, name: &str, server: &Server) -> Result<Self> {
        Self::connect_until(store, name, server, Instant::now() + server.timeout())
    }

    fn connect_until(
        store: &Store,
        name: &str,
        server: &Server,
        deadline: Instant,
    ) -> Result<Self> {
        let mut s = Self::new(store, name, server)?;
        let init = s.rpc(
            "initialize",
            json!({
                "protocolVersion":VERSION, "capabilities":{},
                "clientInfo":{"name":"librestation","version":env!("CARGO_PKG_VERSION")}
            }),
            deadline,
            SETUP_RETRIES,
        )?;
        let version = init["protocolVersion"].as_str().ok_or(BAD_REPLY)?;
        if !matches!(version, VERSION | "2025-06-18" | "2025-03-26") {
            return Err("unsupported MCP protocol version".into());
        }
        s.version = Some(version.into());
        s.info = ServerInfo::from_init(&init, &server.description);
        s.post(
            &json!({"jsonrpc":"2.0","method":"notifications/initialized"}),
            deadline,
            SETUP_RETRIES,
        )?;
        if !init["capabilities"]["tools"].is_object() {
            return Err("server does not provide MCP tools".into());
        }
        s.list(deadline)?;
        Ok(s)
    }

    pub fn tools(&self) -> &[Tool] {
        &self.tools
    }

    pub fn description(&self) -> String {
        self.info.describe(&self.tools)
    }

    pub fn expired(&self) -> bool {
        self.expired
    }

    pub fn refresh(&mut self) -> Result<()> {
        self.list(Instant::now() + self.server.timeout())
    }

    fn list(&mut self, deadline: Instant) -> Result<()> {
        let mut params = json!({});
        let mut tools = Vec::new();
        let mut seen = HashSet::new();
        let mut size = 0;
        for _ in 0..32 {
            let result = self.rpc("tools/list", params.clone(), deadline, SETUP_RETRIES)?;
            for item in result["tools"].as_array().ok_or(BAD_REPLY)? {
                let Some(name) = item["name"].as_str() else {
                    continue;
                };
                if name.is_empty()
                    || name.len() > 256
                    || name.chars().any(char::is_control)
                    || !self.server.allows(name)
                    || item["inputSchema"]["type"] != "object"
                    || !seen.insert(name.to_string())
                {
                    continue;
                }
                let description = item["description"]
                    .as_str()
                    .or_else(|| item["title"].as_str())
                    .unwrap_or(name)
                    .chars()
                    .take(2048)
                    .collect::<String>();
                size += description.len() + item["inputSchema"].to_string().len();
                if tools.len() >= 256 || size > 512 << 10 {
                    return Err("MCP catalog too large, restrict allowed tools with --allow".into());
                }
                tools.push(Tool {
                    name: name.into(),
                    description,
                    schema: item["inputSchema"].clone(),
                });
            }
            match result.get("nextCursor") {
                None | Some(Value::Null) => {
                    self.tools = tools;
                    return Ok(());
                }
                Some(Value::String(cursor))
                    if !cursor.is_empty() && params["cursor"] != *cursor =>
                {
                    params = json!({"cursor":cursor});
                }
                _ => return Err("invalid MCP pagination cursor".into()),
            }
        }
        Err("too many MCP tool pages".into())
    }

    pub fn call(&mut self, name: &str, arguments: &Value) -> Result<String> {
        let deadline = Instant::now() + self.server.timeout();
        output(&self.invoke(name, arguments, deadline, false)?, false)
    }

    /// For local callers that independently guarantee the operation is read-only.
    /// Never derive replay permission from untrusted server annotations.
    pub fn read_only_until(
        &mut self,
        name: &str,
        arguments: &Value,
        deadline: Instant,
    ) -> Result<String> {
        output(&self.invoke(name, arguments, deadline, true)?, true)
    }

    /// Machine-readable consumers get complete data within BODY_LIMIT. The
    /// output format does not authorize retries. Only local policy does.
    pub fn call_data_until(
        &mut self,
        name: &str,
        arguments: &Value,
        deadline: Instant,
    ) -> std::result::Result<String, DataError> {
        let result = self
            .invoke(name, arguments, deadline, false)
            .map_err(DataError::Call)?;
        if result["isError"] == true {
            return Err(DataError::Tool(result["structuredContent"].clone()));
        }
        output(&result, false).map_err(DataError::Call)
    }

    fn invoke(
        &mut self,
        name: &str,
        arguments: &Value,
        deadline: Instant,
        read_only: bool,
    ) -> Result<Value> {
        if !arguments.is_object() {
            return Err("MCP arguments must be a JSON object".into());
        }
        let start = Instant::now();
        let end = deadline.min(start + self.server.timeout());
        let safe = read_only || self.server.read_only_tools.contains(name);
        // A short caller deadline always wins. Reserve part of it for a
        // second attempt even if the first stalls while reading the body.
        let first = if safe {
            start + end.saturating_duration_since(start) / 2
        } else {
            end
        };
        let mut result = self.invoke_once(name, arguments, first);
        if safe && Instant::now() < end {
            if let Some(reason) = retry_reason(&result) {
                log::info!(
                    "mcp: retry=1 reason={reason} elapsed_ms={}",
                    start.elapsed().as_millis()
                );
                if self.expired {
                    *self = Self::connect_until(&self.store, &self.name, &self.server, end)?;
                }
                result = self.invoke_once(name, arguments, end);
            }
        }
        if let Err(e) = &result {
            log::info!(
                "mcp: call_failed reason={} elapsed_ms={}",
                e.retry.unwrap_or("rejected"),
                start.elapsed().as_millis()
            );
        }
        result.map_err(Into::into)
    }

    fn invoke_once(
        &mut self,
        name: &str,
        arguments: &Value,
        deadline: Instant,
    ) -> RpcResult<Value> {
        // Discovery may have changed on reconnection. Never replay a removed tool.
        if !self.tools.iter().any(|t| t.name == name) {
            return Err("unknown or disallowed MCP tool".into());
        }
        self.rpc(
            "tools/call",
            json!({"name":name,"arguments":arguments}),
            deadline,
            0,
        )
    }

    pub fn call_tracked(
        &mut self,
        name: &str,
        arguments: &Value,
    ) -> Result<(String, Option<String>)> {
        self.call_tracked_until(name, arguments, Instant::now() + self.server.timeout())
    }

    pub fn call_tracked_until(
        &mut self,
        name: &str,
        arguments: &Value,
        deadline: Instant,
    ) -> Result<(String, Option<String>)> {
        let result = self.invoke(name, arguments, deadline, false)?;
        let text = output(&result, true)?;
        let run = result["structuredContent"]["runId"]
            .as_str()
            .map(str::to_owned)
            .or_else(|| {
                serde_json::from_str::<Value>(&text).ok()?["runId"]
                    .as_str()
                    .map(str::to_owned)
            })
            .filter(|s| !s.is_empty() && s.len() <= 256);
        Ok((text, run))
    }

    fn post(
        &mut self,
        msg: &Value,
        deadline: Instant,
        mut retries: u8,
    ) -> RpcResult<Response<ureq::Body>> {
        let method = msg["method"].as_str().unwrap_or("request");
        let mut rejected = false;
        let mut refreshed = false;
        loop {
            let token = match &mut self.server.auth {
                Auth::None => None,
                Auth::Bearer(s) => Some(s.as_str()),
                Auth::OAuth(None) => return Err("OAuth login required".into()),
                Auth::OAuth(Some(grant)) => Some(grant.access(
                    &self.store,
                    &self.name,
                    &self.server.url,
                    &self.http,
                    std::mem::take(&mut rejected),
                )?),
            };
            let remaining = deadline
                .checked_duration_since(Instant::now())
                .ok_or("MCP deadline exceeded")?;
            let stream = msg["method"] == "events/stream";
            let mut config = self.http.post(self.server.url.as_str()).config();
            if stream {
                config = config
                    .timeout_global(None)
                    .timeout_connect(Some(remaining))
                    .timeout_recv_response(Some(remaining))
                    .timeout_per_read(Some(Duration::from_secs(30)));
            } else {
                config = config.timeout_global(Some(remaining));
            }
            let mut request = config.build().header("Accept", ACCEPT);
            if stream {
                request = request
                    .header("Mcp-Method", "events/stream")
                    .header("Mcp-Name", SETTLED);
            }
            if let Some(t) = token {
                request = request.header("Authorization", format!("Bearer {t}"));
            }
            if let Some(id) = &self.session_id {
                request = request.header("Mcp-Session-Id", id);
            }
            if let Some(version) = &self.version {
                request = request.header("MCP-Protocol-Version", version);
            }
            // All attempts share the original deadline. Ordinary tool calls
            // have zero retries: a lost response does not imply a failed write.
            let response = match request.send_json(msg) {
                Err(ureq::Error::Io(e))
                    if retries > 0
                        && matches!(
                            e.kind(),
                            std::io::ErrorKind::UnexpectedEof
                                | std::io::ErrorKind::ConnectionReset
                                | std::io::ErrorKind::ConnectionAborted
                                | std::io::ErrorKind::BrokenPipe
                        ) =>
                {
                    retries -= 1;
                    continue;
                }
                Err(e) => {
                    let retry = match &e {
                        ureq::Error::Timeout(_) => Some("timeout"),
                        ureq::Error::Io(err)
                            if matches!(
                                err.kind(),
                                std::io::ErrorKind::TimedOut | std::io::ErrorKind::WouldBlock
                            ) =>
                        {
                            Some("timeout")
                        }
                        ureq::Error::Io(_) | ureq::Error::HostNotFound => Some("connection"),
                        _ => None,
                    };
                    return Err(RpcError {
                        message: format!("MCP {method}: {}", transport(e)),
                        retry,
                    });
                }
                Ok(response) => response,
            };
            let status = response.status().as_u16();
            if status == 401 && !refreshed && matches!(self.server.auth, Auth::OAuth(_)) {
                rejected = true;
                refreshed = true;
                continue;
            }
            if status == 404 && self.session_id.is_some() {
                self.expired = true;
                return Err(RpcError::temporary("expired", "MCP session expired"));
            }
            if !response.status().is_success() {
                let message = format!("MCP HTTP {status}");
                if matches!(status, 408 | 500 | 502 | 503 | 504)
                    && !response.headers().contains_key("retry-after")
                {
                    return Err(RpcError::temporary("http", message));
                }
                return Err(message.into());
            }
            if self.version.is_none() {
                if let Some(id) = response.headers().get("mcp-session-id") {
                    let id = id.to_str().map_err(|_| BAD_REPLY)?;
                    if id.is_empty() || !id.bytes().all(|b| b.is_ascii_graphic()) {
                        return Err("invalid MCP session ID".into());
                    }
                    self.session_id = Some(id.into());
                }
            }
            return Ok(response);
        }
    }

    fn rpc(
        &mut self,
        method: &str,
        params: Value,
        deadline: Instant,
        retries: u8,
    ) -> RpcResult<Value> {
        let id = self.next_id;
        self.next_id += 1;
        let msg = json!({"jsonrpc":"2.0","id":id,"method":method,"params":params});
        let mut response = self.post(&msg, deadline, retries)?;
        let sse = response
            .headers()
            .get("content-type")
            .and_then(|h| h.to_str().ok())
            .is_some_and(|s| {
                s.split(';')
                    .next()
                    .unwrap_or("")
                    .trim()
                    .eq_ignore_ascii_case("text/event-stream")
            });
        let body = response.body_mut().with_config().limit(BODY_LIMIT);
        let mut reply: Value = if sse {
            read_events(BufReader::new(body.reader()), |msg| {
                Ok((msg["id"] == id && msg.get("method").is_none()).then_some(msg))
            })
            .map_err(|e| RpcError::temporary("stream", e))?
        } else {
            body.read_json()
                .map_err(|_| RpcError::temporary("body", BAD_REPLY))?
        };
        if reply["jsonrpc"] != "2.0" || reply["id"] != id || reply.get("method").is_some() {
            return Err("unexpected MCP response ID or version".into());
        }
        if let Some(error) = reply.get("error") {
            // Error messages can echo private headers, URLs or arguments.
            return Err(RpcError {
                message: format!(
                    "MCP {method} RPC error {}",
                    error["code"].as_i64().unwrap_or(-1)
                ),
                retry: (error["data"]["retryable"] == true).then_some("rpc"),
            });
        }
        if !reply["result"].is_object() {
            return Err(BAD_REPLY.into());
        }
        Ok(reply["result"].take())
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        let Some(id) = self.session_id.as_ref().filter(|_| !self.expired) else {
            return;
        };
        let mut request = self
            .http
            .delete(self.server.url.as_str())
            .config()
            .timeout_global(Some(Duration::from_secs(1)))
            .build()
            .header("Mcp-Session-Id", id)
            .header(
                "MCP-Protocol-Version",
                self.version.as_deref().unwrap_or(VERSION),
            );
        let token = match &self.server.auth {
            Auth::Bearer(token) => Some(token.as_str()),
            Auth::OAuth(Some(grant)) => Some(grant.token()),
            _ => None,
        };
        if let Some(t) = token {
            request = request.header("Authorization", format!("Bearer {t}"));
        }
        let _ = request.call();
    }
}

/// T3 Code's SEP-3415 extension is stateless and independent of the tools
/// session. A null cursor starts at the live edge. Heartbeats advance it too.
pub fn follow(
    store: &Store,
    name: &str,
    server: &Server,
    cursor: &mut Option<String>,
    mut receive: impl FnMut(Option<Completion>) -> bool,
) -> Result<()> {
    let mut s = Session::new(store, name, server)?;
    let args = match &server.wake {
        Wake::Off => return Err("events disabled".into()),
        Wake::Project(id) => json!({"projectIds":[id]}),
        Wake::Thread(id) => json!({"threadIds":[id]}),
        _ => json!({}),
    };
    s.version = Some(EVENTS_VERSION.into());
    let msg = json!({"jsonrpc":"2.0","id":1,"method":"events/stream","params":{
        "name":SETTLED,"arguments":args,"cursor":cursor,"maxAgeMs":300000,"heartbeatMs":10000,
        "_meta":{
            "io.modelcontextprotocol/protocolVersion":EVENTS_VERSION,
            "io.modelcontextprotocol/clientCapabilities":{"extensions":{"io.modelcontextprotocol/events":{}}},
            "io.modelcontextprotocol/clientInfo":{"name":"librestation","version":env!("CARGO_PKG_VERSION")}
        }
    }});
    let response = s.post(&msg, Instant::now() + server.timeout(), SETUP_RETRIES)?;
    let mut active = false;
    read_events(
        BufReader::new(
            response
                .into_body()
                .into_with_config()
                .limit(8 << 20)
                .reader(),
        ),
        |msg| {
            let p = &msg["params"];
            if msg["jsonrpc"] != "2.0" || p["_meta"]["io.modelcontextprotocol/subscriptionId"] != 1
            {
                return Err("invalid MCP event subscription".into());
            }
            let event = match msg["method"].as_str() {
                Some("notifications/events/active") => {
                    active = true;
                    None
                }
                Some("notifications/events/heartbeat") if active => None,
                Some("notifications/events/event") if active && p["name"] == SETTLED => {
                    completion(&p["data"], &server.wake)
                }
                Some("notifications/events/terminated") => {
                    return Err("MCP event subscription terminated".into())
                }
                _ => return Err("unexpected MCP stream message".into()),
            };
            if let Some(next) = p["cursor"].as_str().filter(|s| s.len() <= 4096) {
                *cursor = Some(next.to_string());
            }
            Ok((!receive(event)).then_some(()))
        },
    )
}

fn completion(data: &Value, wake: &Wake) -> Option<Completion> {
    if data["type"] != SETTLED || data["isSubagentChild"] == true {
        return None;
    }
    match wake {
        Wake::Off => return None,
        Wake::Thread(id) if data["threadId"] != *id => return None,
        Wake::Project(id) if data["projectId"] != *id => return None,
        _ => {}
    }
    let run_id = data["runId"]
        .as_str()
        .filter(|s| !s.is_empty() && s.len() <= 256)?;
    let outcome = match data["outcome"].as_str()? {
        "completed" => Outcome::Completed,
        "failed" => Outcome::Failed,
        "interrupted" => Outcome::Interrupted,
        "cancelled" => Outcome::Cancelled,
        _ => return None,
    };
    Some(Completion {
        run_id: run_id.into(),
        outcome,
    })
}

/// SSE may carry comments, empty priming events and progress notifications.
/// Read up to our reply, even if the server keeps the stream open.
fn read_events<T>(
    reader: impl BufRead,
    mut receive: impl FnMut(Value) -> Result<Option<T>>,
) -> Result<T> {
    let mut data = String::new();
    for line in reader.lines() {
        let line = line.map_err(|_| BAD_REPLY)?;
        if let Some(part) = line.strip_prefix("data:") {
            data.push_str(part.trim_start());
            data.push('\n');
        } else if line.is_empty() {
            if !data.trim().is_empty() {
                let msg: Value = serde_json::from_str(&data).map_err(|_| BAD_REPLY)?;
                if let Some(value) = receive(msg)? {
                    return Ok(value);
                }
            }
            data.clear();
        }
    }
    Err("MCP event stream ended before the response".into())
}

/// A single nested record can crowd out later matches and the pagination
/// cursor. Only shorten oversized pages of named records for voice lookup.
fn compact_list(raw: &str) -> Option<String> {
    let mut page: Value = serde_json::from_str(raw).ok()?;
    let mut shortened = false;
    for rows in page
        .as_object_mut()?
        .values_mut()
        .filter_map(Value::as_array_mut)
    {
        if !rows.iter().all(|row| {
            (row["id"].is_string() || row["id"].is_number())
                && (row["name"].is_string() || row["title"].is_string())
        }) {
            continue;
        }
        for row in rows {
            let fields = row.as_object_mut()?;
            let before = fields.len();
            fields.retain(|key, v| {
                !v.is_null()
                    && (matches!(
                        key.as_str(),
                        "id" | "name" | "title" | "status" | "state" | "archivedAt" | "deletedAt"
                    ) || key.ends_with("Id")
                        || key.ends_with("_id")
                        || v.is_boolean())
            });
            shortened |= fields.len() != before;
        }
    }
    shortened.then(|| page.to_string())
}

fn output(result: &Value, voice: bool) -> Result<String> {
    let mut parts = Vec::new();
    if let Some(data) = result.get("structuredContent").filter(|d| d.is_object()) {
        parts.push(data.to_string());
    }
    for block in result["content"].as_array().into_iter().flatten() {
        // Do not feed base64 images/audio or fetch linked resources for the model.
        let text = match block["type"].as_str() {
            Some("text") => block["text"].as_str(),
            Some("resource") => block["resource"]["text"].as_str(),
            _ => None,
        };
        if let Some(text) = text {
            if !result["structuredContent"].is_object() || result["isError"] == true {
                parts.push(text.into());
            }
        }
    }
    if parts.is_empty() {
        if result["content"].as_array().is_none_or(|a| !a.is_empty()) {
            return Err("MCP tool returned no readable result".into());
        }
        parts.push("[]".into());
    }
    let mut raw = parts.join("\n");
    // Machine-readable consumers need complete JSON (bounded by BODY_LIMIT).
    if !voice && result["isError"] != true {
        return Ok(raw);
    }
    if result["isError"] != true && raw.chars().nth(VOICE_LIMIT).is_some() {
        if let Some(compact) = compact_list(&raw) {
            raw = compact;
        }
    }
    let mut text: String = raw.chars().take(VOICE_LIMIT).collect();
    if text.len() < raw.len() {
        text.push_str("\n[truncated]");
    }
    if result["isError"] == true {
        return Err(format!("MCP tool failed: {text}"));
    }
    Ok(text)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn server_description_priority_and_limits() {
        let init = json!({
            "serverInfo":{"name":"archive", "title":"  Library\n \tOne", "description":"Find\u{001b} books"},
            "instructions":"server hints",
        });
        assert_eq!(
            ServerInfo::from_init(&init, "").describe(&[]),
            "Library One — Find books"
        );
        assert_eq!(
            ServerInfo::from_init(&init, "Каталог").describe(&[]),
            "Library One — Каталог"
        );
        let init =
            json!({"serverInfo":{"name":"archive","title":" "},"instructions":"я".repeat(1000)});
        let text = ServerInfo::from_init(&init, "  ").describe(&[]);
        assert_eq!(text, format!("archive — {}", "я".repeat(512)));
    }

    #[test]
    fn only_launches_are_tracked_for_own_announcements() {
        assert!(Wake::Own.tracks_launch("t3_thread_launch"));
        assert!(Wake::Own.tracks_launch("t3_thread_send"));
        assert!(!Wake::Own.tracks_launch("t3_thread_read"));
        assert!(!Wake::Off.tracks_launch("t3_thread_send"));
    }

    #[test]
    fn oversized_named_lists_preserve_late_matches_and_cursor_for_voice_only() {
        let page = json!({"records":[
            {"id":"1","title":"other","details":["x".repeat(15000)]},
            {"id":2,"name":"Example","ownerId":"org","enabled":false,"attachments":["large"],"archivedAt":null}
        ],"nextCursor":2});
        for reply in [
            json!({"structuredContent":page}),
            json!({"content":[{"type":"text","text":page.to_string()}]}),
        ] {
            let voice = output(&reply, true).unwrap();
            let data: Value = serde_json::from_str(&voice).unwrap();
            assert_eq!(
                data["records"][1],
                json!({"id":2,"name":"Example","ownerId":"org","enabled":false})
            );
            assert_eq!(data["nextCursor"], 2);
            assert_eq!(output(&reply, false).unwrap(), page.to_string());
        }
        let small = json!({"records":[{"id":"a","name":"Small","details":[1,2]}]});
        assert_eq!(
            output(&json!({"structuredContent":small}), true).unwrap(),
            small.to_string()
        );
        let large = json!({"structuredContent":{"messages":[{"id":4,"body":"x".repeat(15000)}]}});
        assert!(output(&large, true).unwrap().ends_with("[truncated]"));
    }
}
