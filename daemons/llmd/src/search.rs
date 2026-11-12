//! Web search for the thinking model: DuckDuckGo without an API key.
//! Tries the HTML endpoint (POST, GET), then the lite one, then the
//! instant-answer API; an anti-bot page counts as a failed attempt. Results are cached for two
//! minutes.

use scraper::{Html, Selector};
use std::collections::HashMap;
use std::sync::Mutex;
use std::time::{Duration, Instant};

const UA: &str = "Mozilla/5.0 (X11; Linux x86_64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/135.0.0.0 Safari/537.36";
const CACHE_TTL: Duration = Duration::from_secs(120);
const MAX_BODY: u64 = 2 << 20;

#[derive(Debug, Clone, PartialEq)]
pub struct Hit {
    pub title: String,
    pub url: String,
    pub snippet: String,
}

pub struct Search {
    agent: ureq::Agent,
    timeout: Duration,
    cache: Mutex<HashMap<String, (Instant, Vec<Hit>)>>,
}

enum Page {
    Hits(Vec<Hit>),
    NoResults,
    Blocked,
    Unexpected,
}

impl Search {
    pub fn new(agent: ureq::Agent) -> Self {
        Search {
            agent,
            timeout: Duration::from_secs(20),
            cache: Mutex::new(HashMap::new()),
        }
    }

    pub fn with_timeout(agent: ureq::Agent, timeout: Duration) -> Self {
        let mut search = Self::new(agent);
        search.timeout = timeout;
        search
    }

    pub fn search(&self, query: &str, max: usize) -> Result<Vec<Hit>, String> {
        let query = query.trim();
        let max = max.clamp(1, 10);
        if let Some((t, hits)) = self.cache.lock().unwrap().get(query) {
            if t.elapsed() < CACHE_TTL {
                return Ok(hits.iter().take(max).cloned().collect());
            }
        }
        if query.is_empty() {
            return Err("query required".into());
        }
        let deadline = Instant::now() + self.timeout;
        let mut errors = Vec::new();
        let mut blocked = false;
        let attempts: [(&str, &str, bool); 4] = [
            ("html_post", "https://html.duckduckgo.com/html/", true),
            ("html_get", "https://html.duckduckgo.com/html/", false),
            ("lite_post", "https://lite.duckduckgo.com/lite/", true),
            ("lite_get", "https://lite.duckduckgo.com/lite/", false),
        ];
        for (name, url, post) in attempts {
            match self.fetch(url, query, post, deadline) {
                Ok(body) => match parse_page(&body, url.contains("lite")) {
                    Page::Hits(h) => return Ok(self.keep(query, h, max)),
                    Page::NoResults => return Ok(vec![]),
                    Page::Blocked => {
                        blocked = true;
                        errors.push(format!("{name}: anti-bot challenge"));
                    }
                    Page::Unexpected => errors.push(format!("{name}: no results")),
                },
                Err(e) => errors.push(format!("{name}: {e}")),
            }
        }
        match self.instant_answer(query, deadline) {
            Ok(h) if !h.is_empty() => return Ok(self.keep(query, h, max)),
            Ok(_) => errors.push("instant answer: nothing".into()),
            Err(e) => errors.push(format!("instant answer: {e}")),
        }
        let what = if blocked {
            "DuckDuckGo blocked automated search"
        } else {
            "DuckDuckGo returned no results"
        };
        Err(format!("{what}: {}", errors.join("; ")))
    }

    fn keep(&self, query: &str, hits: Vec<Hit>, max: usize) -> Vec<Hit> {
        self.cache
            .lock()
            .unwrap()
            .insert(query.to_string(), (Instant::now(), hits.clone()));
        hits.into_iter().take(max).collect()
    }

    fn fetch(
        &self,
        url: &str,
        query: &str,
        post: bool,
        deadline: Instant,
    ) -> Result<String, String> {
        let hdr = |r: ureq::RequestBuilder<ureq::typestate::WithoutBody>| {
            r.header(
                "Accept",
                "text/html,application/xhtml+xml,application/xml;q=0.9,*/*;q=0.8",
            )
            .header("Accept-Language", "en-US,en;q=0.9")
            .header("Referer", "https://duckduckgo.com/")
            .header("User-Agent", UA)
        };
        let resp = if post {
            self.agent
                .post(url)
                .header(
                    "Accept",
                    "text/html,application/xhtml+xml,application/xml;q=0.9,*/*;q=0.8",
                )
                .header("Accept-Language", "en-US,en;q=0.9")
                .header("Referer", "https://duckduckgo.com/")
                .header("User-Agent", UA)
                .config()
                .timeout_global(Some(crate::tools::remaining(deadline)?))
                .build()
                .send_form([("q", query)])
        } else {
            hdr(self.agent.get(url).query("q", query))
                .config()
                .timeout_global(Some(crate::tools::remaining(deadline)?))
                .build()
                .call()
        };
        let mut r = resp.map_err(|e| e.to_string())?;
        let s = r.status().as_u16();
        if s >= 400 {
            return Err(format!("HTTP {s}"));
        }
        r.body_mut()
            .with_config()
            .limit(MAX_BODY)
            .read_to_string()
            .map_err(|e| e.to_string())
    }

    fn instant_answer(&self, query: &str, deadline: Instant) -> Result<Vec<Hit>, String> {
        let mut r = self
            .agent
            .get("https://api.duckduckgo.com/")
            .query("q", query)
            .query("format", "json")
            .query("no_html", "1")
            .query("skip_disambig", "1")
            .header("User-Agent", UA)
            .config()
            .timeout_global(Some(crate::tools::remaining(deadline)?))
            .build()
            .call()
            .map_err(|e| e.to_string())?;
        if r.status().as_u16() >= 400 {
            return Err(format!("HTTP {}", r.status()));
        }
        let v: serde_json::Value = r
            .body_mut()
            .with_config()
            .limit(MAX_BODY)
            .read_json()
            .map_err(|e| e.to_string())?;
        let mut hits = Vec::new();
        let mut add = |title: String, url: &str, text: &str| {
            if !url.is_empty()
                && !text.is_empty()
                && hits.len() < 10
                && !hits.iter().any(|h: &Hit| h.url == url)
            {
                hits.push(Hit {
                    title,
                    url: url.into(),
                    snippet: text.trim().into(),
                });
            }
        };
        let s = |v: &serde_json::Value| v.as_str().unwrap_or("").to_string();
        if !s(&v["AbstractText"]).is_empty() {
            let heading = s(&v["Heading"]);
            add(
                if heading.is_empty() {
                    title_of(&s(&v["AbstractText"]))
                } else {
                    heading
                },
                &s(&v["AbstractURL"]),
                &s(&v["AbstractText"]),
            );
        }
        fn walk(t: &serde_json::Value, add: &mut dyn FnMut(String, &str, &str)) {
            let (url, text) = (
                t["FirstURL"].as_str().unwrap_or(""),
                t["Text"].as_str().unwrap_or(""),
            );
            if !url.is_empty() {
                add(title_of(text), url, text);
            }
            for n in t["Topics"].as_array().into_iter().flatten() {
                walk(n, add);
            }
        }
        for t in v["Results"]
            .as_array()
            .into_iter()
            .chain(v["RelatedTopics"].as_array())
            .flatten()
        {
            walk(t, &mut add);
        }
        Ok(hits)
    }
}

fn title_of(text: &str) -> String {
    for sep in [" - ", " — ", ": "] {
        if let Some((p, _)) = text.split_once(sep) {
            if !p.trim().is_empty() {
                return p.trim().into();
            }
        }
    }
    text.chars().take(80).collect()
}

/// DuckDuckGo wraps results in `//duckduckgo.com/l/?uddg=<url>`.
fn real_url(href: &str) -> String {
    let href = if let Some(rest) = href.strip_prefix("//") {
        format!("https://{rest}")
    } else {
        href.to_string()
    };
    if let Some(q) = href.split_once('?').map(|(_, q)| q) {
        for kv in q.split('&') {
            if let Some(v) = kv.strip_prefix("uddg=") {
                return pct_decode(v);
            }
        }
    }
    href
}

fn pct_decode(s: &str) -> String {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        match b[i] {
            b'%' if i + 3 <= b.len() => match std::str::from_utf8(&b[i + 1..i + 3])
                .ok()
                .and_then(|h| u8::from_str_radix(h, 16).ok())
            {
                Some(v) => {
                    out.push(v);
                    i += 3;
                    continue;
                }
                None => out.push(b'%'),
            },
            b'+' => out.push(b' '),
            c => out.push(c),
        }
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn text_of(e: scraper::ElementRef) -> String {
    e.text()
        .collect::<Vec<_>>()
        .join("")
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

fn parse_page(body: &str, lite: bool) -> Page {
    let doc = Html::parse_document(body);
    let sel = |s: &str| Selector::parse(s).unwrap();
    let mut hits = Vec::new();
    if lite {
        let snippet_sel = sel("td.result-snippet");
        let links: Vec<_> = doc.select(&sel("a.result-link")).collect();
        let snippets: Vec<_> = doc.select(&snippet_sel).collect();
        for (i, a) in links.iter().enumerate() {
            let (title, href) = (text_of(*a), a.value().attr("href").unwrap_or(""));
            if !title.is_empty() && !href.is_empty() {
                hits.push(Hit {
                    title,
                    url: real_url(href),
                    snippet: snippets.get(i).map(|s| text_of(*s)).unwrap_or_default(),
                });
            }
        }
    } else {
        let (a_sel, a2_sel, snip_sel) = (
            sel("a.result__a"),
            sel(".result__title a"),
            sel(".result__snippet"),
        );
        for r in doc.select(&sel(".result")) {
            let Some(a) = r.select(&a_sel).next().or_else(|| r.select(&a2_sel).next()) else {
                continue;
            };
            let (title, href) = (text_of(a), a.value().attr("href").unwrap_or(""));
            if title.is_empty() || href.is_empty() {
                continue;
            }
            let snippet = r.select(&snip_sel).next().map(text_of).unwrap_or_default();
            hits.push(Hit {
                title,
                url: real_url(href),
                snippet,
            });
        }
    }
    if !hits.is_empty() {
        return Page::Hits(hits);
    }
    let lower = body.to_lowercase();
    if [
        "anomaly-modal",
        "bots use duckduckgo too",
        "automated requests",
        "please complete the following challenge",
    ]
    .iter()
    .any(|m| lower.contains(m))
    {
        return Page::Blocked;
    }
    let no_results = doc
        .select(&sel(".no-results, .no-results__message, td"))
        .map(|e| text_of(e).to_lowercase())
        .any(|t| t.starts_with("no results found") || t == "no more results.");
    if no_results {
        Page::NoResults
    } else {
        Page::Unexpected
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_html_and_lite_pages() {
        let html = r#"<div class="result"><h2 class="result__title"><a class="result__a" href="//duckduckgo.com/l/?uddg=https%3A%2F%2Fexample.com%2Fa%3Fb%3D1&rut=x">Example  A</a></h2>
            <a class="result__snippet">Snippet <b>one</b></a></div>"#;
        match parse_page(html, false) {
            Page::Hits(h) => assert_eq!(
                h,
                vec![Hit {
                    title: "Example A".into(),
                    url: "https://example.com/a?b=1".into(),
                    snippet: "Snippet one".into()
                }]
            ),
            _ => panic!("no hits"),
        }
        let lite = r#"<table><tr><td><a class="result-link" href="https://x.org/">X</a></td></tr><tr><td class="result-snippet">About x</td></tr></table>"#;
        assert!(matches!(parse_page(lite, true), Page::Hits(h) if h[0].snippet == "About x"));
        assert!(matches!(
            parse_page(
                "<div id='anomaly-modal'>bots use duckduckgo too</div>",
                false
            ),
            Page::Blocked
        ));
        assert!(matches!(
            parse_page(
                "<div class='no-results'>No results found for x</div>",
                false
            ),
            Page::NoResults
        ));
    }
}
