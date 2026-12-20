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
const ACCEPT: &str = "application/json, text/event-stream";
const BAD_REPLY: &str = "invalid or oversized MCP response";

#[derive(Clone, Serialize)]
pub struct Tool {
    pub name: String,
    pub description: String,
    #[serde(rename = "inputSchema")]
    pub schema: Value,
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

pub struct Session {
    store: Store,
    name: String,
    server: Server,
    http: ureq::Agent,
    session_id: Option<String>,
    version: Option<String>,
    next_id: u64,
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
            tools: Vec::new(),
            expired: false,
        })
    }

    pub fn connect(store: &Store, name: &str, server: &Server) -> Result<Self> {
        let mut s = Self::new(store, name, server)?;
        let deadline = Instant::now() + server.timeout();
        let init = s.rpc(
            "initialize",
            json!({
                "protocolVersion":VERSION, "capabilities":{},
                "clientInfo":{"name":"librestation","version":env!("CARGO_PKG_VERSION")}
            }),
            deadline,
        )?;
        let version = init["protocolVersion"].as_str().ok_or(BAD_REPLY)?;
        if !matches!(version, VERSION | "2025-06-18" | "2025-03-26") {
            return Err("unsupported MCP protocol version".into());
        }
        s.version = Some(version.into());
        s.post(
            &json!({"jsonrpc":"2.0","method":"notifications/initialized"}),
            deadline,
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
            let result = self.rpc("tools/list", params.clone(), deadline)?;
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
        self.call_tracked(name, arguments).map(|(text, _)| text)
    }

    pub fn call_tracked(
        &mut self,
        name: &str,
        arguments: &Value,
    ) -> Result<(String, Option<String>)> {
        if !arguments.is_object() {
            return Err("MCP arguments must be a JSON object".into());
        }
        if !self.tools.iter().any(|t| t.name == name) {
            return Err("unknown or disallowed MCP tool".into());
        }
        let result = self.rpc(
            "tools/call",
            json!({"name":name,"arguments":arguments}),
            Instant::now() + self.server.timeout(),
        )?;
        let text = output(&result)?;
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

    fn post(&mut self, msg: &Value, deadline: Instant) -> Result<Response<ureq::Body>> {
        // Only an explicit authentication rejection permits re-sending a call.
        // On a timeout or transport failure a write may already have happened.
        for rejected in [false, true] {
            let token = match &mut self.server.auth {
                Auth::None => None,
                Auth::Bearer(s) => Some(s.as_str()),
                Auth::OAuth(None) => return Err("OAuth login required".into()),
                Auth::OAuth(Some(grant)) => Some(grant.access(
                    &self.store,
                    &self.name,
                    &self.server.url,
                    &self.http,
                    rejected,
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
            let response = request.send_json(msg).map_err(transport)?;
            let status = response.status().as_u16();
            if status == 401 && !rejected && matches!(self.server.auth, Auth::OAuth(_)) {
                continue;
            }
            if status == 404 && self.session_id.is_some() {
                self.expired = true;
                return Err("MCP session expired".into());
            }
            if !response.status().is_success() {
                return Err(format!("MCP HTTP {status}"));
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
        unreachable!()
    }

    fn rpc(&mut self, method: &str, params: Value, deadline: Instant) -> Result<Value> {
        let id = self.next_id;
        self.next_id += 1;
        let msg = json!({"jsonrpc":"2.0","id":id,"method":method,"params":params});
        let mut response = self.post(&msg, deadline)?;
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
            })?
        } else {
            body.read_json().map_err(|_| BAD_REPLY)?
        };
        if reply["jsonrpc"] != "2.0" || reply["id"] != id || reply.get("method").is_some() {
            return Err("unexpected MCP response ID or version".into());
        }
        if let Some(error) = reply.get("error") {
            // Error messages can echo private headers, URLs or arguments.
            return Err(format!(
                "MCP {method} RPC error {}",
                error["code"].as_i64().unwrap_or(-1)
            ));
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
    let response = s.post(&msg, Instant::now() + server.timeout())?;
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

fn output(result: &Value) -> Result<String> {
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
    let raw = parts.join("\n");
    let mut text: String = raw.chars().take(12000).collect();
    if text.len() < raw.len() {
        text.push_str("\n[truncated]");
    }
    if result["isError"] == true {
        return Err(format!("MCP tool failed: {text}"));
    }
    Ok(text)
}
