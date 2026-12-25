//! One-way import of settings that changed owners. Runs on the station so
//! private URLs and voice settings never have to leave the device.
use serde_json::{json, Value};
use std::{fs, io, path::Path};

fn read(path: &Path) -> io::Result<Value> {
    let v: Value = serde_json::from_slice(&fs::read(path)?)?;
    if v.is_object() {
        Ok(v)
    } else {
        Err(io::Error::other(format!(
            "{}: expected object",
            path.display()
        )))
    }
}

fn write(dir: &fs::File, path: &Path, v: &Value) -> io::Result<()> {
    ls_ipc::write_locked(dir, path, format!("{v:#}\n").as_bytes())
}

// Fill gaps left by an interrupted migration, keeping edits and private values intact.
fn merge(adapter: &mut Value, saved: &Value, field: &str) -> io::Result<()> {
    match (adapter, saved) {
        (Value::Object(to), Value::Object(from)) => {
            for (key, value) in from {
                if let Some(existing) = to.get_mut(key) {
                    merge(existing, value, &format!("{field}.{key}"))?;
                } else {
                    to.insert(key.clone(), value.clone());
                }
            }
            Ok(())
        }
        (a, b) if a == b => Ok(()),
        _ => Err(io::Error::other(format!(
            "{field} conflicts with mediad.json"
        ))),
    }
}

pub fn run(dir: &Path) -> io::Result<()> {
    let media = dir.join("mediad.json");
    // The daemons save their settings to the same files.
    let lock = &ls_ipc::lock_dir(&media)?;
    if media.try_exists()? {
        let mut cfg = read(&media)?;
        let old = cfg.clone();
        let audio = cfg["outputs"]["audio"] == true;
        for (name, section) in [
            ("airplay", &cfg["airplay"]),
            ("auvren", &cfg["music"]["auvren"]),
        ] {
            let path = dir.join(format!("{name}.json"));
            let exists = path.try_exists()?;
            if section.is_null() && (exists || name == "auvren") {
                continue;
            }
            let mut adapter = section.clone();
            if !adapter.is_null() && !adapter.is_object() {
                return Err(io::Error::other(format!("invalid {name} configuration")));
            }
            adapter["mode"] = cfg.get("mode").cloned().unwrap_or(json!("sim"));
            adapter["outputs"] = json!({"audio":audio,"mixer":cfg["outputs"]["mixer"]==true});
            if exists {
                let saved = read(&path)?;
                merge(&mut adapter, &saved, &format!("{name}.json"))?;
                if saved == adapter {
                    continue;
                }
            }
            write(lock, &path, &adapter)?;
        }
        cfg.as_object_mut().unwrap().remove("airplay");
        if !cfg["music"].is_null() && !cfg["music"].is_object() {
            return Err(io::Error::other("invalid music configuration"));
        }
        if cfg["music"]["default_provider"].is_null() {
            cfg["music"]["default_provider"] = json!("tidal");
        }
        cfg["music"].as_object_mut().unwrap().remove("auvren");
        if old != cfg {
            write(lock, &media, &cfg)?;
        }
    }

    let main = dir.join("maind.json");
    let assistant = dir.join("llmd.json");
    if main.try_exists()? && assistant.try_exists()? {
        let mut cfg = read(&main)?;
        let old = cfg.clone();
        let llm = read(&assistant)?;
        for (path, value) in [
            (
                "hardware.playback",
                llm.get("playback").cloned().unwrap_or(json!("null")),
            ),
            (
                "hardware.outputs.audio",
                json!(llm["mode"] == "device" && llm["outputs"]["audio"] == true),
            ),
            ("timer.chime", json!(llm["timer_chime"] != false)),
            ("alarm.chime", json!(llm["alarm_chime"] != false)),
        ] {
            let mut field = &mut cfg;
            for k in path.split('.') {
                if field.is_null() {
                    *field = json!({});
                }
                field = field
                    .as_object_mut()
                    .ok_or_else(|| io::Error::other(format!("invalid {path}")))?
                    .entry(k)
                    .or_insert(Value::Null);
            }
            if field.is_null() {
                *field = value;
            }
        }
        if old != cfg {
            write(lock, &main, &cfg)?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn write(path: &Path, v: &Value) -> io::Result<()> {
        super::write(&ls_ipc::lock_dir(path)?, path, v)
    }

    #[test]
    fn interrupted_split_preserves_both_configs_on_conflict() -> io::Result<()> {
        let tmp = tempfile::tempdir()?;
        let media = tmp.path().join("mediad.json");
        let adapter = tmp.path().join("auvren.json");
        let old = json!({"music":{"auvren":{"url":"http://library.local","pcm":"default"}}});
        write(&media, &old)?;
        let edited = json!({"url":"http://other.local"});
        write(&adapter, &edited)?;
        assert!(run(tmp.path()).is_err());
        assert_eq!(read(&media)?, old);
        assert_eq!(read(&adapter)?, edited);

        write(&adapter, &json!({}))?;
        run(tmp.path())?;
        assert_eq!(read(&adapter)?["url"], "http://library.local");
        assert_eq!(read(&adapter)?["pcm"], "default");
        assert!(read(&media)?["music"].get("auvren").is_none());
        Ok(())
    }

    #[test]
    fn splits_once_and_preserves_output_policy_and_edits() -> io::Result<()> {
        let tmp = tempfile::tempdir()?;
        let dir = tmp.path();
        run(dir)?;
        let main = dir.join("maind.json");
        let media = dir.join("mediad.json");
        let airplay = dir.join("airplay.json");
        write(&airplay, &json!({"enabled":true, "outputs":{"mixer":true}}))?;
        write(
            &main,
            &json!({"display":{"time_format":"12h"},"hardware":{"outputs":{"audio":false}}}),
        )?;
        write(
            &dir.join("llmd.json"),
            &json!({"mode":"device","outputs":{"audio":true},"playback":"alsa:test","timer_chime":false}),
        )?;
        write(
            &media,
            &json!({"mode":"device","outputs":{"mixer":true},"airplay":{"name":"Room"},
            "music":{"auvren":{"url":"http://library.local"},"fallback_providers":["auvren"]}}),
        )?;
        run(dir)?;
        assert_eq!(read(&airplay)?["outputs"]["audio"], false);
        assert_eq!(read(&airplay)?["enabled"], true);
        assert_eq!(read(&airplay)?["name"], "Room");
        assert_eq!(
            read(&dir.join("auvren.json"))?["url"],
            "http://library.local"
        );
        assert_eq!(
            read(&media)?["music"],
            json!({"default_provider":"tidal","fallback_providers":["auvren"]})
        );
        let cfg = read(&main)?;
        assert_eq!(cfg["hardware"]["outputs"]["audio"], false);
        assert_eq!(cfg["hardware"]["playback"], "alsa:test");
        assert_eq!(cfg["timer"]["chime"], false);
        assert_eq!(cfg["display"]["time_format"], "12h");
        write(&airplay, &json!({"name":"Renamed"}))?;
        run(dir)?;
        assert_eq!(read(&airplay)?["name"], "Renamed");
        assert_eq!(cfg, read(&main)?);
        Ok(())
    }
}
