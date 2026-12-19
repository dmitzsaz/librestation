//! `world_time`: the time in any IANA zone, now or at a given wall-clock moment. The tz database
//! is bundled into the binary (the station has no /usr/share/zoneinfo). The speaker's own zone
//! comes from maind's geolocation (`set_home_zone`).

use jiff::civil::DateTime;
use jiff::tz::TimeZone;
use jiff::{Timestamp, Zoned};
use serde_json::{json, Value};
use std::sync::Mutex;

static HOME: Mutex<Option<String>> = Mutex::new(None);

/// The speaker's IANA zone (e.g. `Europe/Moscow`), or None while unknown.
pub fn set_home_zone(zone: Option<String>) {
    *HOME.lock().unwrap() = zone.filter(|z| TimeZone::get(z).is_ok());
}

pub fn home_zone() -> Option<String> {
    HOME.lock().unwrap().clone()
}

/// Today's date where the speaker is (UTC while the zone is unknown).
pub fn home_today() -> jiff::civil::Date {
    let tz = home_zone()
        .and_then(|z| TimeZone::get(&z).ok())
        .unwrap_or(TimeZone::UTC);
    Timestamp::now().to_zoned(tz).date()
}

pub fn world_time(a: &Value) -> Result<Value, String> {
    let home = home_zone();
    let mut zones: Vec<String> = a["zones"]
        .as_array()
        .map(|v| {
            v.iter()
                .filter_map(|z| z.as_str().map(|s| s.trim().to_string()))
                .filter(|s| !s.is_empty())
                .collect()
        })
        .unwrap_or_default();
    if zones.is_empty() {
        zones.push(home.clone().unwrap_or_else(|| "UTC".into()));
    }
    zones.truncate(12);
    let moment = match super::string(a, "at") {
        "" => Timestamp::now(),
        at => {
            let dt: DateTime = at
                .replace(' ', "T")
                .parse()
                .map_err(|e| format!("at: {e} (expected YYYY-MM-DDTHH:MM)"))?;
            let zone = match super::string(a, "at_zone") {
                "" => home.clone().unwrap_or_else(|| "UTC".into()),
                z => z.to_string(),
            };
            let tz = TimeZone::get(&zone).map_err(|e| format!("at_zone {zone}: {e}"))?;
            dt.to_zoned(tz).map_err(|e| e.to_string())?.timestamp()
        }
    };
    let times: Vec<Value> = zones
        .iter()
        .map(|z| match TimeZone::get(z) {
            Ok(tz) => describe(z, &moment.to_zoned(tz)),
            Err(e) => json!({ "zone": z, "error": e.to_string() }),
        })
        .collect();
    Ok(json!({ "home_zone": home, "times": times }))
}

fn describe(name: &str, z: &Zoned) -> Value {
    let info = z.time_zone().to_offset_info(z.timestamp());
    json!({
        "zone": name,
        "local": z.strftime("%Y-%m-%d %H:%M").to_string(),
        "weekday": z.strftime("%A").to_string(),
        "utc_offset": z.offset().to_string(),
        "abbreviation": info.abbreviation(),
        "dst": info.dst().is_dst(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn converts_a_wall_clock_moment() {
        let v = world_time(&json!({
            "zones": ["Asia/Tokyo", "America/New_York", "Nowhere/Land"],
            "at": "2026-07-01 12:00", "at_zone": "Europe/Moscow"
        }))
        .unwrap();
        let t = &v["times"];
        assert_eq!(t[0]["local"], "2026-07-01 18:00"); // MSK +3 → JST +9
        assert_eq!(t[1]["local"], "2026-07-01 05:00"); // EDT −4
        assert_eq!(t[1]["dst"], true);
        assert!(t[2]["error"].is_string());
    }
}
