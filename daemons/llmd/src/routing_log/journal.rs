//! The dialogue as it happened: what was said, what was delegated, which
//! route it took and what came back. Enabled by `dialogue_log`, kept on this
//! device only. Never emit it over IPC or in the service log.
use crate::Daemon;
use serde_json::{json, Value};
use std::io::Write;
use std::os::unix::fs::OpenOptionsExt;
use std::path::PathBuf;

const ROTATE: u64 = 2 * 1024 * 1024;

fn sensitive(lower: &str) -> bool {
    [
        "sk-",
        "bearer ",
        "парол",
        "токен",
        "token",
        "password",
        "passcode",
        "secret",
        "пинкод",
        "пин-код",
        "пин код",
        "cvv",
    ]
    .iter()
    .any(|s| lower.contains(s))
        || lower
            .split(|c: char| !c.is_alphanumeric())
            .any(|w| w.len() >= 6 && w.bytes().all(|b| b.is_ascii_digit()) || w.len() > 64)
}

/// Text the external classifier may see.
pub(crate) fn eligible(text: &str) -> bool {
    if text.trim().is_empty() || text.len() > 512 || text.chars().any(char::is_control) {
        return false;
    }
    let lower = text.to_lowercase().replace('ё', "е");
    !sensitive(&lower)
        && !["agent_answer", "agent_telegram", "://", "@"]
            .iter()
            .any(|s| lower.contains(s))
        && !lower.split(|c: char| !c.is_alphanumeric()).any(|w| {
            matches!(w, "ключ" | "код" | "пин" | "key" | "code" | "pin" | "otp")
                || ["секрет", "логин", "платеж", "оплат"]
                    .iter()
                    .any(|prefix| w.starts_with(prefix))
        })
}

#[derive(Default)]
pub(crate) struct Journal {
    path: Option<PathBuf>,
}

impl Journal {
    pub(crate) fn new(path: Option<PathBuf>) -> Self {
        Self { path }
    }

    fn write(&self, row: &Value) {
        let Some(path) = &self.path else { return };
        let result = (|| {
            if path.metadata().is_ok_and(|m| m.len() >= ROTATE) {
                std::fs::rename(path, path.with_extension("jsonl.1"))?;
            }
            let mut file = std::fs::OpenOptions::new()
                .append(true)
                .create(true)
                .mode(0o600)
                .open(path)?;
            file.write_all(format!("{row}\n").as_bytes())
        })();
        if let Err(e) = result {
            log::warn!("dialogue log: {}", e.kind());
        }
    }
}

impl Daemon {
    fn journal(&self, event: &str, id: Option<&str>, fields: Value) {
        if self.journal.path.is_none() {
            return;
        }
        let at = jiff::Timestamp::now().as_millisecond();
        let mut row = json!({"at_ms":at,"session":self.gen,"turn":self.routing.turn,"event":event});
        if let Some(seq) = id.and_then(|id| self.routing.seq(id)) {
            row["seq"] = json!(seq);
        }
        for (k, v) in fields.as_object().into_iter().flatten() {
            row[k] = v.clone();
        }
        self.journal.write(&row);
    }

    pub(crate) fn journal_text(&self, event: &str, id: Option<&str>, text: &str) {
        let text: String = if sensitive(&text.to_lowercase().replace('ё', "е")) {
            "[hidden]".into()
        } else {
            text.chars().take(2000).collect()
        };
        self.journal(event, id, json!({"text":text}));
    }

    pub(crate) fn journal_route(&self, id: &str, summary: &Value) {
        self.journal("route", Some(id), summary.clone());
    }

    pub(crate) fn record_failure(&self, id: &str, reason: &str) {
        self.journal("failure", Some(id), json!({"reason":reason}));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    #[test]
    fn journal_is_private_appended_and_bounded() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("dialogue.jsonl");
        let journal = Journal::new(Some(path.clone()));
        journal.write(&json!({"n":1}));
        journal.write(&json!({"n":2}));
        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            "{\"n\":1}\n{\"n\":2}\n"
        );
        assert_eq!(path.metadata().unwrap().permissions().mode() & 0o777, 0o600);
        std::fs::write(&path, vec![b'x'; ROTATE as usize]).unwrap();
        journal.write(&json!({"n":3}));
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "{\"n\":3}\n");
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 2);
    }

    #[test]
    fn no_agent_messages_or_obvious_credentials_reach_the_classifier() {
        for t in [
            "Потуши свет",
            "Поставь музыку про погоду",
            "Таймер на 20 минут",
        ] {
            assert!(eligible(t));
        }
        for t in [
            "agent_answer да",
            "agent_telegram погода",
            "Какая погода и отправь пароль",
            "API key",
            "токен доступа",
            "PIN 1234",
            "https://example.com",
            "код 143911",
        ] {
            assert!(!eligible(t), "{t}");
        }
        for (text, hidden) in [
            ("token abc", true),
            ("пин-код 1234", true),
            ("включи код доступа", false),
        ] {
            assert_eq!(sensitive(text), hidden, "{text}");
        }
    }
}
