//! HTTP field names are an allowlist. Each service validates and persists its own settings.
use crate::state::Station;
use ls_ipc::{RpcError, RpcResult};
use serde_json::{json, Map, Value};

const OWNERS: &[(&str, &[&str])] = &[
    (
        "maind",
        &[
            "city",
            "timezone",
            "time_format",
            "dnd_schedule",
            "wake_word",
        ],
    ),
    (
        "llmd",
        &[
            "assistant_voice",
            "assistant_language",
            "assistant_focus",
            "assistant_idle_ms",
        ],
    ),
    ("airplay", &["airplay_enabled", "airplay_name"]),
];

pub fn get(station: &Station) -> Value {
    let mut out = Map::new();
    let mut words = Value::Null;
    let mut custom = Value::Null;
    for &(service, keys) in OWNERS {
        let v = station
            .call(service, "settings.get", Value::Null)
            .unwrap_or_default();
        for &key in keys {
            out.insert(key.into(), v[key].clone());
        }
        match service {
            "maind" => words = v["wake_word_options"].clone(),
            "llmd" => custom = v["custom_wake_word"].clone(),
            _ => (),
        }
    }
    out.insert("wake_word_options".into(), options(&words, &custom));
    out.into()
}

// Neither model filenames nor audio settings are exposed to clients.
fn options(words: &Value, custom: &Value) -> Value {
    let Some(custom) = custom.as_str() else {
        return json!([]);
    };
    let mut choices = Vec::new();
    for id in words.as_array().into_iter().flatten() {
        let label = match id.as_str() {
            Some("custom") if !custom.is_empty() => custom,
            Some("alisa") => "Алиса",
            Some("yasmina") => "Ясмина",
            Some("yandex") => "Яндекс",
            _ => continue,
        };
        choices.push(json!({"id":id,"label":label}));
    }
    choices.into()
}

pub fn patch(station: &Station, changes: &Map<String, Value>) -> RpcResult {
    for (key, value) in changes {
        if value.is_null() || !OWNERS.iter().any(|(_, keys)| keys.contains(&key.as_str())) {
            return Err(RpcError::bad_params(format!("invalid setting {key}")));
        }
    }
    if let Some(word) = changes.get("wake_word") {
        let assistant = station.call("llmd", "settings.get", Value::Null)?;
        if !assistant["custom_wake_word"].is_string()
            || (word == "custom" && assistant["custom_wake_word"] == "")
        {
            return Err(RpcError::bad_params("unavailable wake word"));
        }
    }
    for &(service, keys) in OWNERS {
        let fields: Map<_, _> = keys
            .iter()
            .filter_map(|&k| Some((k.into(), changes.get(k)?.clone())))
            .collect();
        if !fields.is_empty() {
            station.call(service, "settings.set", fields.into())?;
        }
    }
    Ok(json!({"settings":get(station)}))
}
