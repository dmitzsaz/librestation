//! A socket owns the catalog. A single accepted delegation owns its tool calls.
//! Neither a stored event nor a queued result can keep either one alive.
use super::transport::{Command, Outbound};
use crate::{
    hass,
    session::END_SESSION,
    thinker::{self, DeviceCall},
};
use serde::Deserialize;
use serde_json::{json, Value};
use std::collections::HashSet;
use std::sync::{mpsc, Weak};
use std::time::{Duration, Instant};

pub(super) const MAX_FRAME: usize = 32 << 10;
const MAX_CALLS: usize = 16;
const CALL_TIMEOUT: Duration = Duration::from_secs(30);

pub(super) struct Catalog {
    device: DeviceCall,
    tools: Vec<Value>,
}

impl Catalog {
    pub fn new(device: DeviceCall, home: bool) -> Self {
        let mut tools = thinker::station_tools();
        if home {
            tools.extend(hass::definitions());
        }
        for tool in &mut tools {
            let fields = tool.as_object_mut().unwrap();
            fields.retain(|name, _| matches!(name.as_str(), "name" | "description" | "parameters"));
            tool["parameters"]["additionalProperties"] = json!(false);
        }
        Self { device, tools }
    }

    pub fn len(&self) -> usize {
        self.tools.len()
    }

    pub fn offer(&self) -> Result<String, String> {
        let wire = json!({"type":"tools", "tools":self.tools}).to_string();
        if self.len() > 64 || wire.len() > MAX_FRAME {
            return Err("Agent station catalog too large".into());
        }
        Ok(wire)
    }

    fn validate(&self, name: &str, args: &Value) -> Result<(), &'static str> {
        let tool = self
            .tools
            .iter()
            .find(|t| t["name"] == name)
            .ok_or("Unknown station tool")?;
        if !valid(&tool["parameters"], args) {
            return Err("Invalid station tool arguments");
        }
        Ok(())
    }
}

// Only the schema subset used by the local tools. Never accept extra fields,
// even on a nested object, or let a missing argument turn into a default write.
fn valid(schema: &Value, value: &Value) -> bool {
    if schema["enum"]
        .as_array()
        .is_some_and(|options| !options.contains(value))
    {
        return false;
    }
    let within = |n: usize, min: &str, max: &str| {
        n as u64 >= schema[min].as_u64().unwrap_or(0)
            && n as u64 <= schema[max].as_u64().unwrap_or(u64::MAX)
    };
    match schema["type"].as_str() {
        Some("object") => value.as_object().is_some_and(|obj| {
            schema["required"]
                .as_array()
                .into_iter()
                .flatten()
                .all(|key| key.as_str().is_some_and(|k| obj.contains_key(k)))
                && obj.iter().all(|(k, v)| valid(&schema["properties"][k], v))
        }),
        Some("array") => value.as_array().is_some_and(|list| {
            within(list.len(), "minItems", "maxItems")
                && list.iter().all(|v| valid(&schema["items"], v))
        }),
        Some("string") => value.as_str().is_some_and(|s| {
            within(s.chars().count(), "minLength", "maxLength")
                && match schema["pattern"].as_str() {
                    None => true,
                    Some(thinker::ALARM_TIME_PATTERN) => matches!(
                        s.as_bytes(),
                        [b'0'..=b'1', b'0'..=b'9', b':', b'0'..=b'5', b'0'..=b'9']
                            | [b'2', b'0'..=b'3', b':', b'0'..=b'5', b'0'..=b'9']
                    ),
                    _ => false,
                }
        }),
        Some("boolean") => value.is_boolean(),
        Some("integer") if !value.is_i64() && !value.is_u64() => false,
        Some("integer" | "number") => value.as_f64().is_some_and(|n| {
            n >= schema["minimum"].as_f64().unwrap_or(f64::NEG_INFINITY)
                && n <= schema["maximum"].as_f64().unwrap_or(f64::INFINITY)
        }),
        _ => false,
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Call {
    #[serde(rename = "type")]
    _kind: String,
    #[serde(skip, default = "Instant::now")]
    received: Instant,
    pub request_id: String,
    pub call_id: String,
    name: String,
    arguments: Value,
}

impl Call {
    /// Nothing is waiting for this call here. Silence would look like a command
    /// that may have worked, and would cost the agent its connection.
    pub fn refuse(&self, catalog: Weak<Catalog>) -> Receipt {
        Receipt {
            catalog,
            deadline: self.received + CALL_TIMEOUT,
            json: self.result(Err(
                "The speaker no longer accepts commands for this request. Nothing was done.",
            )),
        }
    }

    fn result(&self, result: Result<Value, &'static str>) -> String {
        let mut frame =
            json!({"type":"tool_result","request_id":self.request_id,"call_id":self.call_id});
        let message = match result {
            Ok(mut data) => {
                compact(&mut data);
                frame["result"] = data;
                let wire = frame.to_string();
                if wire.len() <= MAX_FRAME {
                    return wire;
                }
                frame.as_object_mut().unwrap().remove("result");
                "Result too large. Narrow the filter for reads. Do not repeat writes."
            }
            Err(message) => message,
        };
        frame["error"] = json!(message);
        frame.to_string()
    }
}

// Artwork, stream links and provider diagnostics have no use in a voice answer.
fn compact(data: &mut Value) {
    match data {
        Value::Array(items) => items.iter_mut().for_each(compact),
        Value::Object(map) => {
            map.retain(|k, _| {
                let k = k.to_ascii_lowercase();
                !matches!(
                    k.as_str(),
                    "url"
                        | "uri"
                        | "artwork"
                        | "image"
                        | "api_key"
                        | "secret"
                        | "headers"
                        | "token"
                        | "authorization"
                        | "password"
                        | "cookie"
                        | "debug"
                        | "raw"
                ) && !k.ends_with("_url")
                    && !k.ends_with("_token")
            });
            map.values_mut().for_each(compact);
        }
        _ => {}
    }
}

fn execute(home: &mut hass::Home, device: &DeviceCall, call: &Call) -> Result<Value, &'static str> {
    let name = &call.name;
    let args = &call.arguments;
    match name.as_str() {
        "hass_list" | "hass_control" => home.call(name, args)
            .map_err(|_| "Home Assistant could not confirm the action. Identify targets with hass_list before control. Do not retry writes."),
        _ => thinker::station_tool(device, name, args).ok_or("Unknown station tool")?
            .map_err(|_| "Station could not confirm the operation. Do not repeat it."),
    }
}

/// An answer to a call that has no live voice request: the call has just closed
/// it, or came too late. It is still bound to its socket and deadline.
pub(super) struct Receipt {
    pub catalog: Weak<Catalog>,
    pub deadline: Instant,
    pub json: String,
}

/// Move the state to a worker while IPC is running. The voice loop never
/// waits for it, and there is no queue in which a stale write can sit.
pub(super) struct Turn {
    seen: HashSet<String>,
    state: Option<hass::Home>,
    running: Option<mpsc::Receiver<(Option<hass::Home>, Command)>>,
}

impl Turn {
    pub fn new() -> Self {
        Self {
            seen: HashSet::new(),
            state: Some(hass::Home::default()),
            running: None,
        }
    }

    pub fn start(
        &mut self,
        call: Call,
        catalog: Weak<Catalog>,
        frame: Weak<Outbound>,
        can_end_session: bool,
    ) -> Option<Receipt> {
        if self.state.is_none()
            || self.seen.len() >= MAX_CALLS
            || !(1..=80).contains(&call.call_id.len())
            || !call
                .call_id
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
            || !self.seen.insert(call.call_id.clone())
        {
            return None;
        }
        let deadline = call.received + CALL_TIMEOUT;
        // Only a standalone control on the current turn can close a call.
        // No IPC or worker is needed for it. Never take instructions from
        // earlier tool output or a resumed clarification.
        if call.name == END_SESSION && can_end_session && self.seen.len() == 1 {
            let tools = catalog.upgrade()?;
            let request = frame.upgrade()?;
            if !request.live() || Instant::now() >= deadline {
                return None;
            }
            if tools.validate(&call.name, &call.arguments).is_ok() {
                let json = call.result(Ok(json!({"ended":true})));
                return Some(Receipt {
                    catalog,
                    deadline: deadline.min(request.deadline),
                    json,
                });
            }
        }
        let (tx, rx) = mpsc::channel();
        self.running = Some(rx);
        let mut state = self.state.take().unwrap();
        std::thread::spawn(move || {
            let Some(tools) = catalog.upgrade() else {
                return;
            };
            let valid = tools.validate(&call.name, &call.arguments);
            let device = tools.device.clone();
            drop(tools);
            if Instant::now() >= deadline
                || catalog.strong_count() == 0
                || !frame.upgrade().is_some_and(|f| f.live())
            {
                return;
            }
            let mut reusable = true;
            let result = valid.and_then(|_| {
                if call.name == END_SESSION {
                    return Err("Session control unavailable for this turn");
                }
                if call.name == "hass_control" && !state.targets_known(&call.arguments) {
                    return Err("Identify every target with hass_list first");
                }
                log::info!("Agent: station tool {}", call.name);
                let result = execute(&mut state, &device, &call);
                // A failed call may still have written. A rejected one has not.
                reusable = result.is_ok();
                result
            });
            let json = call.result(result);
            if Instant::now() < deadline {
                // Capture the original socket and delegation, even if a
                // clarification is answered while the IPC call is in flight.
                let command = Command::ToolResult {
                    deadline,
                    catalog,
                    frame,
                    json,
                };
                let _ = tx.send((reusable.then_some(state), command));
            }
        });
        None
    }

    /// The agent has not asked the station for anything yet.
    pub fn untouched(&self) -> bool {
        self.seen.is_empty()
    }

    pub fn poll(&mut self) -> Option<Command> {
        let (state, command) = self.running.as_ref()?.try_recv().ok()?;
        self.running = None;
        // A failed call may follow a completed write. No more calls for this turn.
        self.state = state;
        Some(command)
    }

    pub fn readings(self) -> Option<hass::Readings> {
        let home = self.state?;
        home.has_readings().then(|| home.readings())
    }
}

#[cfg(test)]
impl Turn {
    pub fn idle(&self) -> bool {
        self.running.is_none()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;

    fn catalog(home: bool) -> Catalog {
        Catalog::new(Arc::new(|_, _, _| panic!("unexpected IPC")), home)
    }

    #[test]
    fn bounded_catalog_has_only_local_tools_and_configured_home() {
        let plain = catalog(false);
        let home = catalog(true);
        assert_eq!(plain.len() + 2, home.len());
        let wire = home.offer().unwrap();
        let frame: Value = serde_json::from_str(&wire).unwrap();
        let tools = frame["tools"].as_array().unwrap();
        assert_eq!(frame["type"], "tools");
        assert_eq!(tools.len(), home.len());
        let mut names = HashSet::new();
        for tool in tools {
            assert_eq!(tool.as_object().unwrap().len(), 3);
            assert_eq!(tool["parameters"]["type"], "object");
            assert!(names.insert(tool["name"].as_str().unwrap()));
        }
        assert!(names.contains(END_SESSION));
        assert!(home.validate("music_providers", &json!({})).is_ok());
        assert!(home
            .validate(
                "music_enqueue",
                &json!({"query":"Song","provider":"library"})
            )
            .is_ok());
        assert!(home.validate(END_SESSION, &json!({})).is_ok());
        for name in [
            "parallel_search",
            "mcp__test",
            "http_get",
            "maind",
            "media.command",
        ] {
            assert!(!names.contains(name));
        }
        assert!(plain.validate("hass_list", &json!({})).is_err());
        assert!(home.validate("hass_list", &json!({})).is_ok());
        assert!(home
            .validate(
                "hass_control",
                &json!({"action":"turn_on","entity_ids":["light.hall"]})
            )
            .is_ok());
    }

    #[test]
    fn rejects_bad_arguments_before_dispatch() {
        let tools = catalog(true);
        for (name, args) in [
            ("volume_set", json!({})),
            ("volume_set", json!({"level":-1})),
            ("volume_set", json!({"level":101})),
            ("volume_set", json!({"level":0.2})),
            ("volume_get", json!(null)),
            ("volume_get", json!({"method":"volume.set"})),
            (END_SESSION, json!({"session_id":"other"})),
            ("alarm_set", json!({"time":"24:00"})),
            ("alarm_set", json!({"time":"8:10"})),
            ("alarm_set", json!({"weekdays":["monday"]})),
            ("music_search", json!({"query":""})),
            ("music_search", json!({"query":"ж".repeat(201)})),
            ("music_play", json!({"start":{"index":-1}})),
            ("music_play", json!({"start":{"exec":1}})),
            ("ambient_set", json!({"on":1})),
            ("ambient_set", json!({"color":[0,1,2]})),
            ("ambient_set", json!({"color":[0,1,256,3]})),
            ("ambient_set", json!({"brightness":1.1})),
            ("hass_control", json!({"entity_ids":[],"action":"turn_on"})),
            (
                "hass_control",
                json!({"entity_ids":["light.hall"],"action":"turn_on","data":{"service":"x"}}),
            ),
        ] {
            assert!(tools.validate(name, &args).is_err(), "{name} {args}");
        }
        assert!(tools
            .validate("alarm_set", &json!({"time":"23:59"}))
            .is_ok());
        assert!(tools.validate("volume_set", &json!({"level":0})).is_ok());
        assert!(tools
            .validate(
                "ambient_set",
                &json!({"color":[0,1,255,3],"brightness":0.5})
            )
            .is_ok());
    }

    #[test]
    fn local_guards_and_compact_results() {
        let tools = catalog(true);
        let mut home = hass::Home::default();
        let call = Call {
            _kind: "tool_call".into(),
            received: Instant::now(),
            request_id: "r".into(),
            call_id: "c".into(),
            name: "hass_control".into(),
            arguments: json!({"entity_ids":["light.desk"],"action":"turn_on"}),
        };
        assert!(execute(&mut home, &tools.device, &call)
            .unwrap_err()
            .contains("hass_list"));
        let wire = call.result(Ok(
            json!({"tracks":[{"ref":"a","art_url":"private","image":"private","access_token":"secret"}]}),
        ));
        assert_eq!(
            serde_json::from_str::<Value>(&wire).unwrap()["result"],
            json!({"tracks":[{"ref":"a"}]})
        );
        let wire = call.result(Ok(json!({"large":"x".repeat(MAX_FRAME)})));
        assert!(wire.len() < MAX_FRAME);
        let data: Value = serde_json::from_str(&wire).unwrap();
        assert!(data.get("result").is_none() && data["error"].is_string());
    }
}
