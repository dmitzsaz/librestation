//! Local control socket and settings persisted by llmd.
use crate::{prompts::instructions, weather, Channel, Daemon, Input};
use ls_ipc::{RpcError, RpcResult};
use serde::Deserialize;
use serde_json::{json, Value};

impl Daemon {
    pub(super) fn handle(&mut self, method: &str, params: &Value) -> RpcResult {
        match method {
            "thinker.status" => Ok(self.thinker_status()),
            "thinker.reload" => self.reload_thinker().map_err(RpcError::refused),
            "mcp.status" => Ok(self.mcp.status()),
            #[cfg(feature = "wake-samples")]
            "wake.samples.status" => Ok(self.wake.samples.status()),
            "mcp.reload" => self.mcp.reload().map_err(RpcError::refused),
            "settings.get" => Ok(self.settings()),
            "settings.set" => self.set_settings(params),
            "assistant.status" => Ok(json!({
                "state": self.assistant.state,
                "announcement": self.announcement.is_some(),
                "thinker": self.thinker_status(),
                "user_speaking": self.assistant.user_speaking(),
                "transcription_started": self.assistant.transcription_started(),
                "readback_only": self.assistant.readback_only(),
                "wake": *self.wake.status.lock().unwrap(),
                "reply": self.reply.status,
                "focus": self.focus_token.map(|(_, t)| t),
                "delegations": self.assistant.delegations(),
                "last_error": self.last_error,
                "live_model": (self.cfg.session == "gpt-live").then_some(&self.cfg.live_model),
                "session_model": self.session_model,
                // This status also reaches HTTP clients. Keep paired conversations private.
                "history": self.history.iter().rev().take(12).rev()
                    .filter(|_| self.external.is_none())
                    .map(|t| json!({ "user": t.user, "text": t.text })).collect::<Vec<_>>(),
            })),
            "assistant.activate" => {
                self.input(Input::Activate);
                Ok(Value::Null)
            }
            "assistant.cancel" => {
                self.input(Input::Cancel);
                Ok(Value::Null)
            }
            // Typed input for testing; `context: true` adds silent background facts.
            "assistant.say" if self.announcement.is_some() => {
                Err(RpcError::refused("announcement in progress"))
            }
            "assistant.say" => match (params["text"].as_str(), self.session.as_mut()) {
                (Some(t), Some(s)) if params["context"].as_bool() == Some(true) => {
                    s.append(t, Channel::Silent, None);
                    Ok(Value::Null)
                }
                (Some(t), Some(s)) => {
                    self.weather = weather::Weather::default();
                    // Exactly one request. The voice reads the result and keeps
                    // the typed turn in context for subsequent spoken questions.
                    if self.thinker.is_some() {
                        s.append(&format!("The user typed: {t}"), Channel::Silent, None);
                        self.think(None, t.to_owned());
                    } else {
                        s.append(t, Channel::Speak, None);
                    }
                    self.remember(true, t.to_owned());
                    Ok(Value::Null)
                }
                (None, _) => Err(RpcError::bad_params("text required")),
                (_, None) => Err(RpcError::refused(
                    "no conversation: assistant.activate first",
                )),
            },
            m => Err(RpcError::no_method(m)),
        }
    }

    fn settings(&self) -> Value {
        let supports_wake =
            self.cfg.wake_word.is_some() && self.cfg.dual_vqe && self.mic_rate == 16_000;
        json!({"assistant_voice":self.cfg.voice,"assistant_language":self.cfg.language,
            "custom_wake_word":supports_wake.then_some(&self.wake.custom_label),
            "assistant_focus":self.cfg.focus_mode,"assistant_idle_ms":self.cfg.idle_close_ms})
    }

    fn set_settings(&mut self, p: &Value) -> ls_ipc::RpcResult {
        #[derive(Deserialize)]
        #[serde(deny_unknown_fields)]
        struct Patch {
            assistant_voice: Option<String>,
            assistant_language: Option<String>,
            assistant_focus: Option<String>,
            assistant_idle_ms: Option<u32>,
        }
        let patch: Patch = ls_ipc::params(p)?;
        let voice = patch
            .assistant_voice
            .unwrap_or_else(|| self.cfg.voice.clone());
        let lang = patch
            .assistant_language
            .unwrap_or_else(|| self.cfg.language.clone());
        let focus = patch
            .assistant_focus
            .unwrap_or_else(|| self.cfg.focus_mode.clone());
        let idle = patch.assistant_idle_ms.unwrap_or(self.cfg.idle_close_ms);
        if voice.is_empty()
            || voice.len() > 32
            || !voice.bytes().all(|b| b.is_ascii_alphanumeric())
            || lang.trim().is_empty()
            || lang.len() > 40
            || lang.chars().any(char::is_control)
            || !matches!(focus.as_str(), "duck" | "pause")
            || !(1000..=60000).contains(&idle)
        {
            return Err(RpcError::bad_params("invalid assistant settings"));
        }
        ls_ipc::save_settings(
            self.config_path.as_deref(),
            &[
                ("voice", json!(voice)),
                ("language", json!(lang)),
                ("focus_mode", json!(focus)),
                ("idle_close_ms", json!(idle)),
            ],
        )?;
        self.cfg.voice = voice;
        self.cfg.language = lang;
        self.cfg.focus_mode = focus;
        self.cfg.idle_close_ms = idle;
        self.factory
            .configure(&self.cfg.voice, instructions(&self.cfg));
        Ok(self.settings())
    }
}
