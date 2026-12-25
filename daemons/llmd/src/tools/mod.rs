//! Blocking research tools for the thinker.
mod calendar;
pub mod clock;
mod curl;
mod genius;
mod page;
mod sefaria;

use crate::{xsearch::XSearch, Config};
use serde_json::{json, Value};
use std::collections::HashSet;
use std::time::{Duration, Instant};

pub(super) const UA: &str = "Mozilla/5.0 (X11; Linux x86_64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/135.0.0.0 Safari/537.36";
pub(super) const MAX_BODY: u64 = 4 << 20;

pub struct Tools {
    agent: ureq::Agent,
    http_timeout: Duration,
    search_timeout: Duration,
    scrape_timeout: Duration,
    genius_base: String,
    sefaria_base: String,
}

impl Tools {
    pub fn new(agent: ureq::Agent, cfg: &Config) -> Result<Self, String> {
        Ok(Self {
            agent,
            http_timeout: duration(cfg.http_timeout.as_deref(), "HTTP_TIMEOUT", 30)?,
            search_timeout: duration(cfg.search_timeout.as_deref(), "SEARCH_TIMEOUT", 20)?,
            scrape_timeout: duration(cfg.scrape_timeout.as_deref(), "SCRAPE_TIMEOUT", 15)?
                .min(Duration::from_secs(15)),
            genius_base: endpoint(cfg.genius_base_url.clone(), &[], "https://genius.com"),
            sefaria_base: endpoint(cfg.sefaria_base_url.clone(), &[], "https://www.sefaria.org"),
        })
    }

    pub fn definitions(&self, x: &XSearch) -> Vec<Value> {
        let all: Vec<Value> =
            serde_json::from_str(include_str!("schemas.json")).expect("built-in tool schemas");
        all.into_iter()
            .filter(|d| x.keys.users_ready() || !string(d, "name").starts_with("x_"))
            .collect()
    }

    pub fn call(&self, name: &str, a: &Value, x: &XSearch) -> Result<String, String> {
        let result = match name {
            "scrape_url" => self.scrape(a)?,
            "curl" => curl::run(&self.agent, a, self.http_timeout)?,
            "genius_search" => self.genius(a, false)?,
            "genius_get_lyrics" => self.genius(a, true)?,
            "sefaria_search" => self.sefaria_search(a)?,
            "sefaria_get_text" => self.sefaria_text(a)?,
            "world_time" => clock::world_time(a)?,
            "holidays" => calendar::holidays(&self.agent, a, self.http_timeout)?,
            n if n.starts_with("x_") => x.tool(n, a)?,
            _ => return Err(format!("unknown tool {name}")),
        };
        Ok(result.to_string())
    }
}

pub(super) fn string<'a>(a: &'a Value, field: &str) -> &'a str {
    a[field].as_str().unwrap_or("").trim()
}

pub(super) fn required<'a>(a: &'a Value, field: &str) -> Result<&'a str, String> {
    let s = string(a, field);
    if s.is_empty() {
        Err(format!("{field} is required"))
    } else {
        Ok(s)
    }
}

pub(super) fn positive(a: &Value, field: &str, default: usize, max: usize) -> usize {
    a[field]
        .as_u64()
        .filter(|n| *n > 0)
        .map(|n| n.min(max as u64) as usize)
        .unwrap_or(default)
}

/// Config wins over environment; whitespace-only values are unset.
pub(crate) fn setting(cfg: Option<String>, envs: &[&str]) -> Option<String> {
    cfg.into_iter()
        .chain(envs.iter().filter_map(|k| std::env::var(k).ok()))
        .map(|s| s.trim().to_string())
        .find(|s| !s.is_empty())
}

pub(crate) fn endpoint(cfg: Option<String>, envs: &[&str], default: &str) -> String {
    setting(cfg, envs)
        .unwrap_or_else(|| default.into())
        .trim_end_matches('/')
        .into()
}

pub(crate) fn duration(cfg: Option<&str>, env: &str, default_s: u64) -> Result<Duration, String> {
    let value = setting(cfg.map(str::to_string), &[env]);
    let Some(value) = value else {
        return Ok(Duration::from_secs(default_s));
    };
    // Go accepts ns/us/ms/s/m/h durations; humantime accepts those same spellings.
    let d = humantime::parse_duration(&value)
        .map_err(|_| format!("{env}: expected a duration such as 20s"))?;
    if d.is_zero() {
        return Err(format!("{env} must be positive"));
    }
    Ok(d.min(Duration::from_secs(120)))
}

pub(super) fn remaining(deadline: Instant) -> Result<Duration, String> {
    deadline
        .checked_duration_since(Instant::now())
        .filter(|d| !d.is_zero())
        .ok_or_else(|| "tool deadline exceeded".into())
}

pub(super) fn encode(s: &str) -> String {
    url::form_urlencoded::byte_serialize(s.as_bytes())
        .collect::<String>()
        .replace('+', "%20")
}

pub(super) fn cut(s: &str, n: usize) -> String {
    if s.chars().count() > n {
        format!("{}\n...[truncated]", s.chars().take(n).collect::<String>())
    } else {
        s.into()
    }
}

/// Normalize batches before spawning workers so invalid input never starts a partial batch.
pub(super) fn inputs(
    a: &Value,
    single: &str,
    many: &str,
    max: usize,
    fold: bool,
) -> Result<Vec<String>, String> {
    let mut out = Vec::new();
    let mut seen = HashSet::new();
    if a.get(single).is_some_and(|v| !v.is_string()) || a.get(many).is_some_and(|v| !v.is_array()) {
        return Err(format!(
            "{single} must be a string and {many} an array of strings"
        ));
    }
    for v in a
        .get(single)
        .into_iter()
        .chain(a[many].as_array().into_iter().flatten())
    {
        let s = v
            .as_str()
            .ok_or_else(|| format!("{many} must contain strings"))?
            .trim();
        if !s.is_empty() && seen.insert(if fold { s.to_lowercase() } else { s.into() }) {
            out.push(s.into());
        }
    }
    if out.is_empty() || out.len() > max {
        return Err(format!("requires 1-{max} {many}"));
    }
    Ok(out)
}

pub(super) fn batch<T: Sync, R: Send>(
    items: &[T],
    workers: usize,
    run: impl Fn(&T) -> R + Sync,
) -> Vec<R> {
    // Three workers for page reads, five for Genius/X. Preserve input order.
    let next = std::sync::atomic::AtomicUsize::new(0);
    let results = std::sync::Mutex::new(Vec::new());
    std::thread::scope(|scope| {
        for _ in 0..workers.min(items.len()) {
            scope.spawn(|| loop {
                let i = next.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                if i >= items.len() {
                    break;
                }
                let result = run(&items[i]);
                results.lock().unwrap().push((i, result));
            });
        }
    });
    let mut results = results.into_inner().unwrap();
    results.sort_by_key(|(i, _)| *i);
    results.into_iter().map(|(_, r)| r).collect()
}

pub(super) fn read(mut response: ureq::http::Response<ureq::Body>) -> Result<Vec<u8>, String> {
    if !response.status().is_success() {
        return Err(format!("HTTP {}", response.status().as_u16()));
    }
    response
        .body_mut()
        .with_config()
        .limit(MAX_BODY)
        .read_to_vec()
        .map_err(|e| e.to_string())
}

pub(super) fn json_response(response: ureq::http::Response<ureq::Body>) -> Result<Value, String> {
    serde_json::from_slice(&read(response)?).map_err(|e| format!("decode response: {e}"))
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    /// A local HTTP server: one connection for each reply, each a little slow.
    pub(crate) fn serve(replies: Vec<(u16, String)>) -> String {
        use std::io::{BufRead, BufReader, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        std::thread::spawn(move || {
            for (status, body) in replies {
                let (mut socket, _) = listener.accept().unwrap();
                let head = BufReader::new(&socket).lines().map(Result::unwrap);
                head.take_while(|line| !line.is_empty()).for_each(drop);
                std::thread::sleep(Duration::from_millis(30));
                write!(
                    socket,
                    "HTTP/1.1 {status} \r\nConnection: close\r\nContent-Length: {}\r\n\r\n{body}",
                    body.len()
                )
                .unwrap();
            }
        });
        url
    }

    #[test]
    fn batches_trim_deduplicate_and_keep_order() {
        assert_eq!(
            inputs(
                &json!({"query":" A ","queries":["a"," B ",""]}),
                "query",
                "queries",
                5,
                true
            )
            .unwrap(),
            vec!["A", "B"]
        );
        assert!(inputs(&json!({"queries":[1]}), "query", "queries", 5, true).is_err());
        assert_eq!(batch(&[3, 2, 1], 2, |x| x * 2), [6, 4, 2]);
    }
    #[test]
    fn schemas_gate_credentials() {
        let agent = crate::net::agent(None, Duration::from_secs(1)).unwrap();
        let t = Tools::new(agent.clone(), &Config::default()).unwrap();
        for (twitterapi, getxapi, count) in [
            (false, false, 8),
            (true, false, 8),
            (false, true, 11),
            (true, true, 11),
        ] {
            let x = XSearch::new(
                agent.clone(),
                crate::xsearch::XKeys {
                    twitterapi: twitterapi.then(|| "test-only".into()),
                    getxapi: getxapi.then(|| "test-only".into()),
                },
            );
            let schemas = t.definitions(&x);
            assert_eq!(schemas.len(), count);
            let mut unique = HashSet::new();
            for schema in schemas {
                let name = schema["name"].as_str().unwrap();
                assert!(getxapi || !name.starts_with("x_"));
                assert!(unique.insert(name.to_string()));
                assert_eq!(schema["parameters"]["type"], "object");
            }
        }
    }
}
