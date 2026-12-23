//! HTTP field names are an allowlist. Each service validates and persists its own settings.
use crate::state::Station;
use ls_ipc::{RpcError, RpcResult};
use serde_json::{json, Map, Value};

const OWNERS: &[(&str, &[&str])] = &[
    ("maind", &["time_format", "dnd_schedule"]),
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
    for &(service, keys) in OWNERS {
        let v = station
            .call(service, "settings.get", Value::Null)
            .unwrap_or_default();
        for &key in keys {
            out.insert(key.into(), v[key].clone());
        }
    }
    out.into()
}

pub fn patch(station: &Station, changes: &Map<String, Value>) -> RpcResult {
    for (key, value) in changes {
        if value.is_null() || !OWNERS.iter().any(|(_, keys)| keys.contains(&key.as_str())) {
            return Err(RpcError::bad_params(format!("invalid setting {key}")));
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
