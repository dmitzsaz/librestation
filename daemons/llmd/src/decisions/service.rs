//! The services that can answer the questions. All of them get the same
//! questions and give the same answers. A module only translates between them
//! and the API of its service.
mod google;
mod openai;

use super::natural::Decision;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::time::Duration;

#[derive(Clone, Copy, Debug, Default, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub(crate) enum Name {
    #[default]
    Google,
    OpenAi,
}

/// Each service has a key of its own, so that switching never sends a key to
/// the other one.
#[derive(Clone, Debug, Default, Deserialize)]
#[serde(default)]
pub(crate) struct Config {
    pub service: Name,
    pub google_key_file: Option<String>,
    pub openai_key_file: Option<String>,
}

impl Config {
    /// None if Decisions are off.
    pub fn key_file(&self) -> Option<&str> {
        match self.service {
            Name::Google => self.google_key_file.as_deref(),
            Name::OpenAi => self.openai_key_file.as_deref(),
        }
    }
}

pub(super) trait Service: Send + Sync {
    fn endpoint(&self) -> &'static str;

    /// Nearly all answers arrive sooner. Later than this, send a duplicate.
    fn usual(&self) -> Duration;

    /// The header with the key.
    fn auth(&self, key: &str) -> (&'static str, String);

    /// `input` is a text. Each of the `questions` has a `name`,
    /// `instructions` and `choices` with a `value` and maybe a `description`.
    fn request(&self, body: &Value) -> Value;

    /// The answers in the order of the questions.
    fn decision(&self, asked: &[Value], reply: &[u8]) -> Result<Decision, &'static str>;

    /// How long the service itself has worked, in milliseconds.
    fn took(&self, headers: &ureq::http::HeaderMap) -> Option<u32>;
}

impl Name {
    pub(super) fn service(self) -> &'static dyn Service {
        match self {
            Name::Google => &google::Google,
            Name::OpenAi => &openai::OpenAi,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn google_is_the_default_and_never_gets_the_other_key() {
        let read = |v| serde_json::from_value::<Config>(v).unwrap();
        assert_eq!(read(json!({})).key_file(), None);
        let both = json!({"google_key_file":"g","openai_key_file":"o"});
        assert_eq!(read(both).key_file(), Some("g"));
        assert_eq!(read(json!({"openai_key_file":"o"})).key_file(), None);
        let openai = json!({"service":"openai","google_key_file":"g","openai_key_file":"o"});
        assert_eq!(read(openai).key_file(), Some("o"));
    }

    #[test]
    fn both_services_give_the_same_answers() {
        let body = json!({"input":"Включи свет","questions":[
            {"name":"topic","type":"choice","instructions":"What is it about?",
             "choices":[{"value":"home","description":"Lights"},{"value":"other"}]},
            {"name":"count","type":"choice","instructions":"How many?",
             "choices":[{"value":"one"},{"value":"two"}]}]});
        let asked = body["questions"].as_array().unwrap();
        let read = |name: Name, reply: Value| {
            let reply = serde_json::to_vec(&reply).unwrap();
            let decision = name.service().decision(asked, &reply)?;
            let answers = decision.answers.into_iter();
            Ok::<_, &str>(
                answers
                    .map(|a| (a.name, a.kind, a.choice))
                    .collect::<Vec<_>>(),
            )
        };
        let openai = json!({"answers":[
            {"name":"topic","type":"choice","choice":"home","confidence":0.9},
            {"name":"count","type":"choice","choice":"one","confidence":0.9}]});
        let google = json!({"answers":{
            "count":{"type":"choice","choice":"one","probabilities":{"one":0.9,"two":0.1},"confidence":0.9},
            "topic":{"type":"choice","choice":"home","probabilities":{"home":0.9,"other":0.1},"confidence":0.9}},
            "usage":{"total_input_tokens":89}});
        let expected = read(Name::OpenAi, openai).unwrap();
        assert_eq!(expected[0].2.as_deref(), Some("home"));
        assert_eq!(read(Name::Google, google).unwrap(), expected);
        let half = json!({"answers":{"count":{"type":"choice","choice":"one"}}});
        assert_eq!(read(Name::Google, half), Err("invalid_answer"));

        assert_eq!(
            Name::Google.service().request(&body),
            json!({"model":"gemini-decision-2","input":"Включи свет","questions":{
                "topic":{"type":"choice","instructions":"What is it about?","criteria":{"home":"Lights","other":""}},
                "count":{"type":"choice","instructions":"How many?","criteria":{"one":"","two":""}}}})
        );
        let request = Name::OpenAi.service().request(&body);
        assert_eq!(request["questions"], body["questions"]);
        assert!(request["model"].is_string());
    }
}
