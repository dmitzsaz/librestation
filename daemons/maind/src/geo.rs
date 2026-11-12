//! Location and time zone by public IP (GeoIP), with fallbacks.
//!
//! NTP gives UTC only and the firmware has no zoneinfo, so the zone comes from a GeoIP service
//! and is turned into a POSIX rule by [`crate::tzdb`]. Providers are tried in order (`ipinfo`
//! first: the most accurate; then `ip-api`, `ipwho`); plain HTTP, since the requests carry
//! nothing but the station's IP. The last result is cached so the clock is right at boot before
//! the network is up. `display.tz` in the config overrides the zone.

use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::io::{Read, Write};
use std::net::{TcpStream, ToSocketAddrs};
use std::sync::mpsc::Sender;
use std::time::Duration;

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct GeoInfo {
    pub provider: String,
    pub city: Option<String>,
    pub region: Option<String>,
    pub country: Option<String>,
    pub lat: Option<f64>,
    pub lon: Option<f64>,
    /// IANA zone, e.g. `Europe/Moscow`.
    pub timezone: Option<String>,
    /// Unix seconds.
    pub updated: u64,
}

struct Provider {
    name: &'static str,
    host: &'static str,
    path: &'static str,
}

const PROVIDERS: &[Provider] = &[
    Provider {
        name: "ipinfo",
        host: "ipinfo.io",
        path: "/json",
    },
    Provider {
        name: "ip-api",
        host: "ip-api.com",
        path: "/json/?fields=status,message,city,regionName,country,lat,lon,timezone",
    },
    Provider {
        name: "ipwho",
        host: "ipwho.is",
        path: "/",
    },
];

pub fn known(name: &str) -> bool {
    PROVIDERS.iter().any(|p| p.name == name)
}

fn s(v: &Value, k: &str) -> Option<String> {
    v.get(k)
        .and_then(Value::as_str)
        .filter(|x| !x.is_empty())
        .map(str::to_string)
}

/// Provider-specific JSON → [`GeoInfo`]; `None` if the answer is an error or has no zone.
pub fn parse(provider: &str, body: &str) -> Option<GeoInfo> {
    let v: Value = serde_json::from_str(body).ok()?;
    let mut g = GeoInfo {
        provider: provider.to_string(),
        ..Default::default()
    };
    match provider {
        "ipinfo" => {
            g.city = s(&v, "city");
            g.region = s(&v, "region");
            g.country = s(&v, "country");
            g.timezone = s(&v, "timezone");
            if let Some((a, b)) = s(&v, "loc").as_deref().and_then(|l| l.split_once(',')) {
                g.lat = a.trim().parse().ok();
                g.lon = b.trim().parse().ok();
            }
        }
        "ip-api" => {
            if v.get("status").and_then(Value::as_str) != Some("success") {
                return None;
            }
            g.city = s(&v, "city");
            g.region = s(&v, "regionName");
            g.country = s(&v, "country");
            g.timezone = s(&v, "timezone");
            g.lat = v.get("lat").and_then(Value::as_f64);
            g.lon = v.get("lon").and_then(Value::as_f64);
        }
        "ipwho" => {
            if v.get("success").and_then(Value::as_bool) == Some(false) {
                return None;
            }
            g.city = s(&v, "city");
            g.region = s(&v, "region");
            g.country = s(&v, "country");
            g.timezone = v.get("timezone").and_then(|t| s(t, "id"));
            g.lat = v.get("latitude").and_then(Value::as_f64);
            g.lon = v.get("longitude").and_then(Value::as_f64);
        }
        _ => return None,
    }
    g.timezone.is_some().then_some(g)
}

/// Minimal HTTP/1.0 GET (no chunked encoding, no redirects).
fn http_get(host: &str, path: &str, timeout: Duration) -> Result<String, String> {
    let addrs: Vec<_> = (host, 80)
        .to_socket_addrs()
        .map_err(|e| format!("{host}: {e}"))?
        .collect();
    let mut last = format!("{host}: no address");
    for a in addrs {
        match TcpStream::connect_timeout(&a, timeout) {
            Ok(mut st) => {
                st.set_read_timeout(Some(timeout)).ok();
                st.set_write_timeout(Some(timeout)).ok();
                let req = format!("GET {path} HTTP/1.0\r\nHost: {host}\r\nUser-Agent: librestation\r\nAccept: application/json\r\nConnection: close\r\n\r\n");
                st.write_all(req.as_bytes())
                    .map_err(|e| format!("{host}: {e}"))?;
                let mut buf = Vec::new();
                st.take(256 * 1024)
                    .read_to_end(&mut buf)
                    .map_err(|e| format!("{host}: {e}"))?;
                let text = String::from_utf8_lossy(&buf);
                let (head, body) = text
                    .split_once("\r\n\r\n")
                    .ok_or_else(|| format!("{host}: malformed response"))?;
                let status = head.lines().next().unwrap_or("");
                if !status.split_whitespace().nth(1).is_some_and(|c| c == "200") {
                    return Err(format!("{host}: {status}"));
                }
                return Ok(body.to_string());
            }
            Err(e) => last = format!("{host} ({a}): {e}"),
        }
    }
    Err(last)
}

/// Tries the providers in order; the first answer with a time zone wins.
pub fn lookup(order: &[String], timeout: Duration) -> Result<GeoInfo, String> {
    let mut errors = Vec::new();
    for name in order {
        let Some(p) = PROVIDERS.iter().find(|p| p.name == name) else {
            errors.push(format!("{name}: unknown provider"));
            continue;
        };
        match http_get(p.host, p.path, timeout) {
            Ok(body) => match parse(p.name, &body) {
                Some(mut g) => {
                    g.updated = std::time::SystemTime::now()
                        .duration_since(std::time::UNIX_EPOCH)
                        .map(|d| d.as_secs())
                        .unwrap_or(0);
                    return Ok(g);
                }
                None => errors.push(format!("{name}: no time zone in answer")),
            },
            Err(e) => errors.push(e),
        }
    }
    Err(errors.join("; "))
}

/// Background lookups: now, then every `refresh`; on failure retries with back-off
/// (30 s … 30 min). Results are sent to the main loop, which applies them.
pub fn spawn<T: Send + 'static>(
    order: Vec<String>,
    refresh: Duration,
    tx: Sender<T>,
    wrap: fn(GeoInfo) -> T,
) {
    std::thread::Builder::new()
        .name("geo".into())
        .spawn(move || {
            let mut backoff = Duration::from_secs(30);
            loop {
                match lookup(&order, Duration::from_secs(10)) {
                    Ok(g) => {
                        log::info!(
                            "geo via {}: {} / {}",
                            g.provider,
                            g.city.as_deref().unwrap_or("?"),
                            g.timezone.as_deref().unwrap_or("?")
                        );
                        if tx.send(wrap(g)).is_err() {
                            return;
                        }
                        backoff = Duration::from_secs(30);
                        std::thread::sleep(refresh);
                    }
                    Err(e) => {
                        log::warn!("geo lookup failed: {e}; retry in {} s", backoff.as_secs());
                        std::thread::sleep(backoff);
                        backoff = (backoff * 2).min(Duration::from_secs(1800));
                    }
                }
            }
        })
        .expect("spawn geo thread");
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_all_providers() {
        let g = parse("ipinfo", r#"{"ip":"1.2.3.4","city":"Moscow","region":"Moscow","country":"RU","loc":"55.7522,37.6156","timezone":"Europe/Moscow"}"#).unwrap();
        assert_eq!(
            (
                g.city.as_deref(),
                g.country.as_deref(),
                g.timezone.as_deref()
            ),
            (Some("Moscow"), Some("RU"), Some("Europe/Moscow"))
        );
        assert_eq!((g.lat, g.lon), (Some(55.7522), Some(37.6156)));
        let g = parse("ip-api", r#"{"status":"success","city":"Moscow","regionName":"Moscow","country":"Russia","lat":55.75,"lon":37.62,"timezone":"Europe/Moscow"}"#).unwrap();
        assert_eq!(g.timezone.as_deref(), Some("Europe/Moscow"));
        assert!(parse("ip-api", r#"{"status":"fail","message":"reserved range"}"#).is_none());
        let g = parse("ipwho", r#"{"success":true,"city":"Moscow","region":"Moscow","country":"Russia","latitude":55.75,"longitude":37.61,"timezone":{"id":"Europe/Moscow","utc":"+03:00"}}"#).unwrap();
        assert_eq!(
            (g.timezone.as_deref(), g.lat),
            (Some("Europe/Moscow"), Some(55.75))
        );
        assert!(parse("ipinfo", r#"{"ip":"1.2.3.4"}"#).is_none());
        assert!(parse("ipinfo", "<html>rate limited</html>").is_none());
    }
}
