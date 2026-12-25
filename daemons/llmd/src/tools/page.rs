//! HTTP-only port of internal/browser/reader.go. No browser is present on the speaker.
use super::*;
use encoding_rs::{Encoding, UTF_8, WINDOWS_1252};
use scraper::{ElementRef, Html, Selector};
use url::Url;

pub(super) fn select(s: &str) -> Selector {
    Selector::parse(s).expect("static selector")
}

pub(super) fn plain(s: &str) -> String {
    Html::parse_fragment(s)
        .root_element()
        .text()
        .collect::<String>()
        .trim()
        .into()
}

/// Block boundaries matter for prose and lyrics; inline markup must not insert spaces.
pub(super) fn text(element: ElementRef<'_>, lyrics: bool) -> String {
    fn walk(e: ElementRef<'_>, out: &mut String, lyrics: bool, depth: usize) {
        if depth > 128 {
            return;
        }
        let name = e.value().name();
        let block = if lyrics {
            matches!(name, "br" | "div")
        } else {
            matches!(
                name,
                "p" | "div"
                    | "section"
                    | "article"
                    | "main"
                    | "h1"
                    | "h2"
                    | "h3"
                    | "h4"
                    | "h5"
                    | "h6"
                    | "li"
                    | "ul"
                    | "ol"
                    | "table"
                    | "tr"
                    | "td"
                    | "th"
                    | "pre"
                    | "blockquote"
                    | "br"
                    | "header"
                    | "footer"
            )
        };
        if block && !lyrics {
            out.push('\n');
        }
        for child in e.children() {
            if let Some(t) = child.value().as_text() {
                out.push_str(t);
            } else if let Some(e) = ElementRef::wrap(child) {
                walk(e, out, lyrics, depth + 1);
            }
        }
        if block {
            out.push('\n');
        }
    }
    let mut out = String::new();
    walk(element, &mut out, lyrics, 0);
    if lyrics {
        let mut lines = Vec::new();
        for line in out.lines() {
            let line = line.trim();
            if !line.is_empty() || lines.last().is_some_and(|l: &&str| !l.is_empty()) {
                lines.push(line);
            }
        }
        lines.join("\n").replace('\u{a0}', " ").trim().into()
    } else {
        out.lines()
            .map(|l| l.split_whitespace().collect::<Vec<_>>().join(" "))
            .filter(|l| !l.is_empty())
            .collect::<Vec<_>>()
            .join("\n")
    }
}

fn charset(content_type: &str) -> Option<&'static Encoding> {
    content_type.split(';').find_map(|part| {
        let (key, value) = part.trim().split_once('=')?;
        if key.trim().eq_ignore_ascii_case("charset") {
            Encoding::for_label(value.trim().trim_matches(['\'', '"']).as_bytes())
        } else {
            None
        }
    })
}

pub(super) fn decode(body: &[u8], content_type: &str) -> String {
    if let Some((encoding, skip)) = Encoding::for_bom(body) {
        return encoding.decode(&body[skip..]).0.into_owned();
    }
    let encoding = charset(content_type)
        .or_else(|| {
            let prefix = String::from_utf8_lossy(&body[..body.len().min(1024)]);
            let doc = Html::parse_document(&prefix);
            doc.select(&select("meta")).find_map(|e| {
                e.value()
                    .attr("charset")
                    .and_then(|s| Encoding::for_label(s.as_bytes()))
                    .or_else(|| {
                        e.value()
                            .attr("http-equiv")
                            .filter(|s| s.eq_ignore_ascii_case("content-type"))?;
                        charset(e.value().attr("content")?)
                    })
            })
        })
        .unwrap_or_else(|| {
            if std::str::from_utf8(body).is_ok() {
                UTF_8
            } else {
                WINDOWS_1252
            }
        });
    encoding.decode(body).0.into_owned()
}

fn remove(doc: &mut Html, selector: &str) {
    let ids: Vec<_> = doc.select(&select(selector)).map(|e| e.id()).collect();
    for id in ids {
        doc.tree.get_mut(id).unwrap().detach();
    }
}

fn gate(title: &str, text: &str) -> bool {
    let title = title.trim().to_lowercase();
    let lower = text.to_lowercase();
    [
        "just a moment...",
        "access denied",
        "attention required! | cloudflare",
    ]
    .contains(&title.as_str())
        || [
            "subscribe to continue reading",
            "sign in to read the full article",
            "log in to read the full article",
        ]
        .iter()
        .any(|m| lower.contains(m))
        || (text.chars().count() <= 1000
            && [
                "enable javascript",
                "javascript is required",
                "verify you are human",
                "checking your browser",
                "please complete the captcha",
                "unfortunately, bots use duckduckgo too",
            ]
            .iter()
            .any(|m| lower.contains(m)))
}

fn snapshot(body: &[u8], content_type: &str, url: &str) -> Result<Value, String> {
    // Match net/http DetectContentType when a server omits the header.
    let content_type = if content_type.is_empty() {
        let prefix = String::from_utf8_lossy(&body[..body.len().min(512)])
            .trim_start()
            .to_ascii_lowercase();
        if [
            "<!doctype html",
            "<html",
            "<head",
            "<body",
            "<title",
            "<div",
            "<p",
            "<h1",
            "<article",
            "<main",
            "<!--",
        ]
        .iter()
        .any(|m| prefix.starts_with(m))
        {
            "text/html"
        } else if body
            .iter()
            .take(512)
            .all(|b| *b >= 0x20 || matches!(b, b'\t' | b'\n' | b'\r'))
        {
            "text/plain"
        } else {
            "application/octet-stream"
        }
    } else {
        content_type
    };
    let media = content_type.to_ascii_lowercase();
    let now = humantime::format_rfc3339(std::time::SystemTime::now()).to_string();
    let html = decode(body, content_type);
    if media.starts_with("text/plain") {
        if html.trim().is_empty() {
            return Err("page contains no text".into());
        }
        return Ok(
            json!({"url":url,"title":"","text":cut(html.trim(),12000),"interactives":[],"created_at":now,"updated_at":now}),
        );
    }
    if !media.starts_with("text/html") && !media.starts_with("application/xhtml+xml") {
        return Err("page is not HTML or plain text".into());
    }
    let mut doc = Html::parse_document(&html);
    let title = doc
        .select(&select("title"))
        .next()
        .map(|e| {
            e.text()
                .collect::<String>()
                .split_whitespace()
                .collect::<Vec<_>>()
                .join(" ")
        })
        .unwrap_or_default();
    let mut base = Url::parse(url).map_err(|_| "page URL must use http or https")?;
    if let Some(href) = doc
        .select(&select("base[href]"))
        .next()
        .and_then(|e| e.value().attr("href"))
    {
        if let Ok(u) = base.join(href) {
            base = u;
        }
    }
    remove(&mut doc, "script, style, noscript, template, iframe, object, embed, svg, canvas, [hidden], [aria-hidden='true'], input[type='hidden']");
    let hidden: Vec<_> = doc
        .select(&select("[style]"))
        .filter(|e| {
            let style = e
                .value()
                .attr("style")
                .unwrap_or("")
                .split_whitespace()
                .collect::<String>()
                .to_lowercase();
            style.contains("display:none") || style.contains("visibility:hidden")
        })
        .map(|e| e.id())
        .collect();
    for id in hidden {
        doc.tree.get_mut(id).unwrap().detach();
    }
    remove(&mut doc, "nav, aside, body > header, body > footer, [role='navigation'], [role='banner'], [role='contentinfo']");
    let body = doc
        .select(&select("body"))
        .next()
        .ok_or("page contains no body")?;
    if gate(&title, &text(body, false))
        || doc
            .select(&select(
                "#challenge-form, #challenge-running, #cf-challenge-running, #anomaly-modal",
            ))
            .next()
            .is_some()
    {
        return Err("page requires JavaScript or an access challenge".into());
    }
    // Select from the body: the document still finds the children of removed nodes.
    let mut content = body;
    for selector in ["[itemprop='articleBody'], article", "main, [role='main']"] {
        if let Some(best) = body
            .select(&select(selector))
            .max_by_key(|e| text(*e, false).chars().count())
        {
            if text(best, false).chars().count() >= 200 {
                content = best;
                break;
            }
        }
    }
    let content_text = text(content, false);
    if content_text.chars().count() < 200 {
        return Err(
            "page has too little rendered text; browser rendering needed (unavailable)".into(),
        );
    }
    let links: Vec<_> = content.select(&select("a[href]")).filter_map(|a| {
        let href = a.value().attr("href")?;
        let u = base.join(href.trim()).ok()?;
        if !matches!(u.scheme(), "http" | "https") { return None }
        Some(json!({"selector":format!("a[href={}]",json!(href)),"tag":"a","text":cut(&text(a,false),300),"href":u.as_str(),"disabled":false}))
    }).take(40).collect();
    Ok(
        json!({"url":url,"title":title,"text":cut(&content_text,12000),"interactives":links,"created_at":now,"updated_at":now}),
    )
}

impl Tools {
    pub(super) fn scrape(&self, a: &Value) -> Result<Value, String> {
        let urls = inputs(a, "url", "urls", 20, false)?;
        for url in &urls {
            let u = Url::parse(url).map_err(|_| "scrape_url requires absolute http/https URLs")?;
            if !matches!(u.scheme(), "http" | "https") || u.host_str().is_none() {
                return Err("scrape_url requires absolute http/https URLs".into());
            }
        }
        let deadline = Instant::now() + self.scrape_timeout;
        let read_one = |url: &String| -> Result<Value, String> {
            let response = self
                .agent
                .get(url)
                .header("User-Agent", UA)
                .header(
                    "Accept",
                    "text/html,application/xhtml+xml,text/plain;q=0.9,*/*;q=0.5",
                )
                .header("Accept-Language", "en-US,en;q=0.9,ru;q=0.8")
                .config()
                .timeout_global(Some(remaining(deadline)?.min(Duration::from_secs(4))))
                .build()
                .call()
                .map_err(|e| e.to_string())?;
            let content_type = response
                .headers()
                .get("content-type")
                .and_then(|v| v.to_str().ok())
                .unwrap_or("")
                .to_string();
            use ureq::ResponseExt;
            let final_url = response.get_uri().to_string();
            let body = read(response)?;
            snapshot(&body, &content_type, &final_url)
        };
        if urls.len() == 1 {
            return read_one(&urls[0]);
        }
        let results = batch(&urls, 3, |url| match read_one(url) {
            Ok(s) => json!({"input_url":url,"snapshot":s}),
            Err(e) => json!({"input_url":url,"error":e}),
        });
        let success = results.iter().filter(|r| r.get("error").is_none()).count();
        Ok(json!({"urls":urls,"success_count":success,"results":results}))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn readable_content_and_relative_links() {
        let page = include_str!("fixtures/article.html");
        let s = snapshot(
            page.as_bytes(),
            "text/html; charset=utf-8",
            "https://example.org/old",
        )
        .unwrap();
        assert_eq!(s["title"], "A readable article");
        let t = s["text"].as_str().unwrap();
        assert!(t.contains("inline text") && t.contains("\nSecond paragraph"));
        assert!(!t.contains("SECRET") && !t.contains("Navigation"));
        assert_eq!(
            s["interactives"][0]["href"],
            "https://example.org/base/next"
        );
    }
    #[test]
    fn charset_gates_and_content_types() {
        let (bytes, _, _) = encoding_rs::WINDOWS_1251.encode("Привет мир");
        assert_eq!(
            decode(&bytes, "text/plain; charset=windows-1251"),
            "Привет мир"
        );
        assert_eq!(
            decode(b"<meta charset=windows-1252>\x93hello\x94", "text/html"),
            "<meta charset=windows-1252>“hello”"
        );
        for (body, content_type, error) in [
            (
                "<title>Access denied</title><body>verify you are human</body>",
                "Text/HTML",
                "page requires JavaScript or an access challenge",
            ),
            (
                "binary",
                "application/pdf",
                "page is not HTML or plain text",
            ),
        ] {
            let result = snapshot(body.as_bytes(), content_type, "https://example.org");
            assert_eq!(result.unwrap_err(), error);
        }
        assert!(snapshot(b"<body>short</body>", "text/html", "https://example.org").is_err());
    }
}
