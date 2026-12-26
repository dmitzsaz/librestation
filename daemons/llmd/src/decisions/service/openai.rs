//! https://developers.openai.com/api/docs/guides/decisions
//! The questions of the station already have the form of this API.
use super::{Decision, Service};
use serde_json::{json, Value};
use std::time::Duration;

pub(super) struct OpenAi;

impl Service for OpenAi {
    fn endpoint(&self) -> &'static str {
        "https://api.openai.com/v1/decisions"
    }

    fn usual(&self) -> Duration {
        Duration::from_millis(500)
    }

    fn auth(&self, key: &str) -> (&'static str, String) {
        ("Authorization", format!("Bearer {key}"))
    }

    fn request(&self, body: &Value) -> Value {
        let mut body = body.clone();
        body["model"] = json!("gpt-6-luna");
        body
    }

    fn decision(&self, _: &[Value], reply: &[u8]) -> Result<Decision, &'static str> {
        serde_json::from_slice(reply).map_err(|_| "invalid_answer")
    }

    fn took(&self, headers: &ureq::http::HeaderMap) -> Option<u32> {
        let ms = headers.get("openai-processing-ms")?;
        ms.to_str().ok()?.parse().ok()
    }
}
