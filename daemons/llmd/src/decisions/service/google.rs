//! https://aistudio.google.com/docs/decisions-api
//! Questions, choices and answers are objects here, keyed by their names.
use super::{super::api::Answer, Decision, Service};
use serde::Deserialize;
use serde_json::{json, Map, Value};
use std::collections::HashMap;
use std::time::Duration;

pub(super) struct Google;

#[derive(Deserialize)]
struct Reply {
    answers: HashMap<String, Chosen>,
}

#[derive(Deserialize)]
struct Chosen {
    #[serde(rename = "type")]
    kind: String,
    choice: Option<String>,
}

fn key(value: &Value) -> String {
    value.as_str().unwrap_or_default().to_owned()
}

fn each(list: &Value, entry: impl Fn(&Value) -> (String, Value)) -> Map<String, Value> {
    list.as_array().into_iter().flatten().map(entry).collect()
}

impl Service for Google {
    fn endpoint(&self) -> &'static str {
        "https://generativelanguage.googleapis.com/v1beta/decisions"
    }

    /// It works for 350 to 600 ms, and duplicates count towards the quota.
    fn usual(&self) -> Duration {
        Duration::from_millis(1000)
    }

    fn auth(&self, key: &str) -> (&'static str, String) {
        ("x-goog-api-key", key.to_owned())
    }

    fn request(&self, body: &Value) -> Value {
        // The description is required, but it can be empty.
        let choice = |c: &Value| (key(&c["value"]), json!(key(&c["description"])));
        let questions = each(&body["questions"], |q| {
            let question = json!({
                "type": q["type"],
                "instructions": q["instructions"],
                "criteria": each(&q["choices"], choice),
            });
            (key(&q["name"]), question)
        });
        json!({"model":"gemini-decision-2","input":body["input"],"questions":questions})
    }

    fn decision(&self, asked: &[Value], reply: &[u8]) -> Result<Decision, &'static str> {
        let mut reply: Reply = serde_json::from_slice(reply).map_err(|_| "invalid_answer")?;
        let answers = asked.iter().map(|question| {
            let name = key(&question["name"]);
            let Chosen { kind, choice } = reply.answers.remove(&name)?;
            Some(Answer { kind, name, choice })
        });
        let answers = answers.collect::<Option<_>>().ok_or("invalid_answer")?;
        Ok(Decision { answers })
    }

    /// `Server-Timing: gfet4t7; dur=144`
    fn took(&self, headers: &ureq::http::HeaderMap) -> Option<u32> {
        let timing = headers.get("server-timing")?.to_str().ok()?;
        timing.split_once("dur=")?.1.parse().ok()
    }
}
