//! internal/tools/genius.go and genius_batch.go, without their browser fallback.
use super::page::{select, text};
use super::*;
use scraper::Html;
use url::Url;

/// A shared limit across batches, including overlapping thinker turns.
#[derive(Default)]
pub(super) struct Slots {
    active: std::sync::Mutex<usize>,
    ready: std::sync::Condvar,
}

struct Slot<'a>(&'a Slots);

impl Slots {
    fn acquire(&self, deadline: Instant) -> Result<Slot<'_>, String> {
        let mut active = self.active.lock().unwrap();
        while *active >= 5 {
            let (guard, _) = self
                .ready
                .wait_timeout(active, remaining(deadline)?)
                .unwrap();
            active = guard;
        }
        remaining(deadline)?;
        *active += 1;
        Ok(Slot(self))
    }
}

impl Drop for Slot<'_> {
    fn drop(&mut self) {
        *self.0.active.lock().unwrap() -= 1;
        self.0.ready.notify_one();
    }
}

fn lyrics_url(raw: &str) -> Result<String, String> {
    let mut u =
        Url::parse(raw.trim()).map_err(|_| "genius_get_lyrics requires absolute Genius URL")?;
    if !matches!(u.scheme(), "http" | "https")
        || !matches!(u.host_str(), Some("genius.com" | "www.genius.com"))
    {
        return Err("genius_get_lyrics supports only http/https genius.com URLs".into());
    }
    // Url removes explicit default ports, so check the original authority too.
    let authority = raw
        .trim()
        .split_once("://")
        .map(|(_, r)| r.split(['/', '?', '#']).next().unwrap_or(""))
        .unwrap_or("");
    if !u.username().is_empty() || u.password().is_some() || authority.contains(['@', ':']) {
        return Err("invalid Genius URL authority".into());
    }
    u.set_scheme("https").map_err(|_| "invalid Genius scheme")?;
    u.set_host(Some("genius.com"))
        .map_err(|_| "invalid Genius host")?;
    u.set_fragment(None);
    Ok(u.into())
}

fn normalize(a: &Value, lyrics: bool) -> Result<Vec<String>, String> {
    let (single, many) = if lyrics {
        ("url", "urls")
    } else {
        ("query", "queries")
    };
    // URL equality is case-sensitive after canonicalizing the Genius authority.
    let mut values = inputs(a, single, many, 10_000, !lyrics)?;
    if lyrics {
        values = values
            .iter()
            .map(|v| lyrics_url(v))
            .collect::<Result<Vec<_>, _>>()?;
        let mut seen = HashSet::new();
        values.retain(|v| seen.insert(v.clone()));
    }
    if values.len() > 5 {
        return Err(format!(
            "genius requires 1-5 {many}; split larger albums into batches"
        ));
    }
    Ok(values)
}

fn parse_search(v: &Value, max: usize) -> Vec<Value> {
    v["response"]["sections"].as_array().into_iter().flatten().flat_map(|s| s["hits"].as_array().into_iter().flatten()).filter_map(|hit| {
        let r = &hit["result"];
        let url = string(r,"url");
        if url.is_empty() { return None }
        Some(json!({"id":r["id"].as_i64().unwrap_or(0),"title":string(r,"title"),"full_title":string(r,"full_title"),"artist":string(&r["primary_artist"],"name"),"url":url,"lyrics_state":string(r,"lyrics_state")}))
    }).take(max).collect()
}

fn parse_lyrics(body: &str, url: &str) -> Result<Value, String> {
    let doc = Html::parse_document(body);
    let chunks: Vec<_> = doc
        .select(&select("[data-lyrics-container='true']"))
        .map(|e| text(e, true))
        .filter(|s| !s.is_empty())
        .collect();
    if chunks.is_empty() {
        return Err("Genius lyrics page did not contain lyrics".into());
    }
    let lyrics = chunks.join("\n");
    let count = lyrics.chars().count();
    let mut out = json!({"url":url,"lyrics":cut(&lyrics,12000),"char_count":count,"truncated":count>12000,"source_note":"Genius lyrics page"});
    for (key, selector) in [("title", "h1"), ("artist", "a[href*='/artists/']")] {
        let s = doc
            .select(&select(selector))
            .next()
            .map(|e| e.text().collect::<String>().trim().to_string())
            .unwrap_or_default();
        if !s.is_empty() {
            out[key] = json!(s);
        }
    }
    Ok(out)
}

impl Tools {
    pub(super) fn genius(&self, a: &Value, lyrics: bool) -> Result<Value, String> {
        let values = normalize(a, lyrics)?;
        let deadline = Instant::now() + self.search_timeout;
        let run = |input: &String| -> Result<Value, String> {
            let _slot = self.genius_slots.acquire(deadline)?;
            let target = if lyrics {
                let u = Url::parse(input).map_err(|_| "invalid Genius URL")?;
                format!(
                    "{}{}{}",
                    self.genius_base,
                    u.path(),
                    u.query().map(|q| format!("?{q}")).unwrap_or_default()
                )
            } else {
                format!("{}/api/search/song", self.genius_base)
            };
            let mut req = self
                .agent
                .get(&target)
                .header("User-Agent", UA)
                .header("Referer", "https://genius.com/")
                .header("Accept-Language", "en-US,en;q=0.9")
                .header(
                    "Accept",
                    if lyrics {
                        "text/html,application/xhtml+xml"
                    } else {
                        "application/json"
                    },
                );
            if !lyrics {
                req = req.query("q", input);
            }
            let response = req
                .config()
                .timeout_global(Some(remaining(deadline)?.min(Duration::from_secs(4))))
                .build()
                .call()
                .map_err(|e| format!("Genius request failed: {e}"))?;
            let body = read(response)?;
            if lyrics {
                parse_lyrics(&page::decode(&body, "text/html"), input)
            } else {
                let v: Value = serde_json::from_slice(&body)
                    .map_err(|_| "Genius search returned non-JSON content")?;
                Ok(json!({"results":parse_search(&v,positive(a,"max_results",5,10))}))
            }
        };
        let many = if lyrics { "urls" } else { "queries" };
        if a[many].as_array().is_none_or(Vec::is_empty) {
            let mut out = run(&values[0])?;
            if !lyrics {
                out["query"] = json!(values[0]);
            }
            return Ok(out);
        }
        let results = batch(&values, 5, |input| {
            let mut r = json!({"source":"genius",if lyrics {"url"} else {"query"}:input});
            match run(input) {
                Ok(data) => r["data"] = data,
                Err(e) => r["error"] = json!(e),
            }
            r
        });
        let ok = results.iter().filter(|r| r.get("error").is_none()).count();
        Ok(json!({"result_sets":results,"success_count":ok,"error_count":results.len()-ok}))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn normalize_genius_authority_and_dedupe() {
        assert_eq!(normalize(&json!({"url":"http://www.genius.com/A-lyrics#x","urls":["https://genius.com/A-lyrics"]}),true).unwrap(),["https://genius.com/A-lyrics"]);
        for url in [
            "https://evil.com/A",
            "https://user@genius.com/A",
            "https://genius.com:443/A",
            "file:///A",
        ] {
            assert!(lyrics_url(url).is_err());
        }
    }
    #[test]
    fn lyrics_keep_br_and_inline_markup() {
        let v = parse_lyrics(
            include_str!("fixtures/lyrics.html"),
            "https://genius.com/A-lyrics",
        )
        .unwrap();
        assert_eq!(
            v["lyrics"],
            "[Verse]\nOne & two\nПривет\n\nSecond stanza\nFinal line"
        );
        assert_eq!(v["artist"], "Artist");
        assert_eq!(
            v["char_count"],
            v["lyrics"].as_str().unwrap().chars().count()
        );
        assert!(parse_lyrics("<body>challenge</body>", "https://genius.com").is_err());
        let v = parse_search(
            &json!({"response":{"sections":[{"hits":[{"result":{"id":1,"url":"https://genius.com/a","title":" Song ","primary_artist":{"name":" A "}}}]}]}}),
            5,
        );
        assert_eq!(v[0]["artist"], "A");
    }
}
