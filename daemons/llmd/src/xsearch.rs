//! X (Twitter) search for the thinking model:
//! tweets via TwitterAPI.io with failover to
//! GetXAPI, users via GetXAPI. Cursor pagination, 429 retries (TwitterAPI.io), tweets reduced to
//! the fields the model needs.

use crate::tools::{batch, cut, duration, endpoint, inputs, positive, remaining, required, string};
use serde_json::{json, Map, Value};
use std::time::{Duration, Instant};

const TWITTERAPI_URL: &str = "https://api.twitterapi.io";
const GETXAPI_URL: &str = "https://api.getxapi.com";
const MAX_PAGES: u32 = 5;
const MAX_BODY: u64 = 2 << 20;

#[derive(Clone, Default)]
pub struct XKeys {
    /// TwitterAPI.io (`X-API-Key`): tweet search.
    pub twitterapi: Option<String>,
    /// GetXAPI (`Bearer`): tweet search fallback, user search.
    pub getxapi: Option<String>,
}

impl XKeys {
    /// Config values, else `TWITTERAPI_IO_API_KEY` / `GETXAPI_API_KEY` from the environment.
    pub fn resolve(twitterapi: Option<String>, getxapi: Option<String>) -> XKeys {
        let clean = |v: Option<String>| v.map(|s| s.trim().to_string()).filter(|s| !s.is_empty());
        let pick = |cfg: Option<String>, envs: &[&str]| {
            clean(cfg).or_else(|| envs.iter().find_map(|k| clean(std::env::var(k).ok())))
        };
        XKeys {
            twitterapi: pick(twitterapi, &["TWITTERAPI_IO_API_KEY", "TWITTERAPI_API_KEY"]),
            getxapi: pick(getxapi, &["GETXAPI_API_KEY", "GETXAPI_TOKEN"]),
        }
    }
    pub fn tweets_ready(&self) -> bool {
        self.twitterapi.is_some() || self.getxapi.is_some()
    }
    pub fn users_ready(&self) -> bool {
        self.getxapi.is_some()
    }
}

pub struct XSearch {
    agent: ureq::Agent,
    pub keys: XKeys,
    twitterapi_url: String,
    getxapi_url: String,
    timeout: Duration,
}

enum Api {
    TwitterApi,
    GetXApi,
}

impl XSearch {
    pub fn new(agent: ureq::Agent, keys: XKeys) -> Self {
        XSearch {
            agent,
            keys,
            twitterapi_url: TWITTERAPI_URL.into(),
            getxapi_url: GETXAPI_URL.into(),
            timeout: Duration::from_secs(20),
        }
    }

    pub fn configured(
        agent: ureq::Agent,
        keys: XKeys,
        cfg: &crate::Config,
    ) -> Result<Self, String> {
        let mut x = Self::new(agent, keys);
        x.twitterapi_url = endpoint(
            cfg.twitterapi_base_url.clone(),
            &["TWITTERAPI_IO_BASE_URL"],
            TWITTERAPI_URL,
        );
        x.getxapi_url = endpoint(
            cfg.getxapi_base_url.clone(),
            &["GETXAPI_BASE_URL"],
            GETXAPI_URL,
        );
        x.timeout = duration(cfg.search_timeout.as_deref(), "SEARCH_TIMEOUT", 20)?
            .max(Duration::from_secs(20));
        Ok(x)
    }

    fn get(
        &self,
        api: &Api,
        path: &str,
        query: &[(&str, &str)],
    ) -> Result<Map<String, Value>, String> {
        self.get_until(api, path, query, Instant::now() + self.timeout)
    }

    fn get_until(
        &self,
        api: &Api,
        path: &str,
        query: &[(&str, &str)],
        deadline: Instant,
    ) -> Result<Map<String, Value>, String> {
        let (base, name) = match api {
            Api::TwitterApi => (&self.twitterapi_url, "TwitterAPI.io"),
            Api::GetXApi => (&self.getxapi_url, "GetXAPI"),
        };
        for attempt in 0..3 {
            let mut req = self
                .agent
                .get(&format!("{base}{path}"))
                .header("Accept", "application/json");
            req = match api {
                Api::TwitterApi => req.header(
                    "X-API-Key",
                    self.keys
                        .twitterapi
                        .as_deref()
                        .ok_or("TwitterAPI.io is not configured")?,
                ),
                Api::GetXApi => req.header(
                    "Authorization",
                    &format!(
                        "Bearer {}",
                        self.keys
                            .getxapi
                            .as_deref()
                            .ok_or("GetXAPI is not configured")?
                    ),
                ),
            };
            for (k, v) in query {
                req = req.query(*k, *v);
            }
            let mut r = req
                .config()
                .timeout_global(Some(remaining(deadline)?))
                .build()
                .call()
                .map_err(|e| format!("{name}: {e}"))?;
            let status = r.status().as_u16();
            let retry_after = r
                .headers()
                .get("retry-after")
                .and_then(|v| v.to_str().ok())
                .unwrap_or("")
                .to_string();
            let body = r
                .body_mut()
                .with_config()
                .limit(MAX_BODY)
                .read_to_string()
                .map_err(|e| format!("{name}: {e}"))?;
            if status == 429 && matches!(api, Api::TwitterApi) && attempt < 2 {
                let delay = retry_wait(&retry_after, &body);
                if delay >= remaining(deadline)? {
                    return Err(format!("{name}: rate limit exceeds tool deadline"));
                }
                std::thread::sleep(delay);
                continue;
            }
            if status >= 400 {
                return Err(format!(
                    "{name} returned HTTP {status}: {}",
                    cut(&body, 200).trim()
                ));
            }
            let v: Map<String, Value> =
                serde_json::from_str(&body).map_err(|e| format!("{name}: {e}"))?;
            if let Some(e) = v
                .get("error")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|e| !e.is_empty())
            {
                return Err(format!("{name}: {}", cut(e, 200)));
            }
            return Ok(v);
        }
        Err(format!("{name}: rate limit retries exceeded"))
    }

    /// Tweets for `query` (X advanced-search syntax), `Latest` or `Top`, up to `pages` pages.
    pub fn tweets(
        &self,
        query: &str,
        query_type: &str,
        pages: u32,
    ) -> (String, Result<Value, String>) {
        let qt = if query_type.eq_ignore_ascii_case("top") {
            "Top"
        } else {
            "Latest"
        };
        let mut errors = Vec::new();
        if self.keys.twitterapi.is_some() {
            match self.paged(
                &Api::TwitterApi,
                "/twitter/tweet/advanced_search",
                &[("query", query), ("queryType", qt)],
                "tweets",
                "has_next_page",
                pages.clamp(1, MAX_PAGES),
            ) {
                Ok(v) => return ("TwitterAPI.io".into(), Ok(v)),
                Err(e) => errors.push(e),
            }
        }
        if self.keys.getxapi.is_some() {
            match self.paged(
                &Api::GetXApi,
                "/twitter/tweet/advanced_search",
                &[("q", query), ("product", qt)],
                "tweets",
                "has_more",
                pages.clamp(1, MAX_PAGES),
            ) {
                Ok(v) => return ("GetXAPI".into(), Ok(v)),
                Err(e) => errors.push(e),
            }
        }
        if errors.is_empty() {
            errors.push("X search is not configured".into());
        }
        ("".into(), Err(errors.join("; ")))
    }

    pub fn users(&self, query: &str, pages: u32) -> Result<Value, String> {
        self.paged(
            &Api::GetXApi,
            "/twitter/user/search",
            &[("q", query)],
            "users",
            "has_more",
            pages.clamp(1, MAX_PAGES),
        )
    }

    fn paged(
        &self,
        api: &Api,
        path: &str,
        base: &[(&str, &str)],
        list: &str,
        more_key: &str,
        pages: u32,
    ) -> Result<Value, String> {
        let mut items: Vec<Value> = Vec::new();
        let mut seen = std::collections::HashSet::new();
        let mut cursor = String::new();
        let mut done_pages = 0;
        let mut has_more = false;
        let deadline = Instant::now() + self.timeout;
        for _ in 0..pages {
            let mut q: Vec<(&str, &str)> = base.to_vec();
            if !cursor.is_empty() {
                q.push(("cursor", &cursor));
            }
            let v = self.get_until(api, path, &q, deadline)?;
            done_pages += 1;
            for it in v.get(list).and_then(Value::as_array).into_iter().flatten() {
                let c = if list == "tweets" {
                    compact_tweet(it, 0)
                } else {
                    compact_user(it)
                };
                let id = c["id"].as_str().unwrap_or("").to_string();
                if c.as_object().is_some_and(|o| !o.is_empty())
                    && (id.is_empty() || seen.insert(id))
                {
                    items.push(c);
                }
            }
            has_more = v.get(more_key).and_then(Value::as_bool).unwrap_or(false);
            let next = v
                .get("next_cursor")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            if !has_more || next.is_empty() {
                break;
            }
            cursor = next;
        }
        Ok(json!({ "pages": done_pages, "count": items.len(), "has_more": has_more, list: items }))
    }
}

fn copy(out: &mut Map<String, Value>, src: &Value, to: &str, from: &str) {
    if let Some(v) = src.get(from).filter(|v| !v.is_null()) {
        out.insert(to.into(), v.clone());
    }
}

fn compact_tweet(t: &Value, depth: u32) -> Value {
    let mut o = Map::new();
    for (to, from) in [
        ("id", "id"),
        ("url", "url"),
        ("text", "text"),
        ("created_at", "createdAt"),
        ("lang", "lang"),
        ("is_reply", "isReply"),
    ] {
        copy(&mut o, t, to, from);
    }
    let mut m = Map::new();
    for (to, from) in [
        ("likes", "likeCount"),
        ("retweets", "retweetCount"),
        ("replies", "replyCount"),
        ("quotes", "quoteCount"),
        ("views", "viewCount"),
    ] {
        copy(&mut m, t, to, from);
    }
    if !m.is_empty() {
        o.insert("metrics".into(), Value::Object(m));
    }
    if let Some(a) = t.get("author").filter(|a| a.is_object()) {
        let mut au = Map::new();
        for (to, from) in [
            ("user_name", "userName"),
            ("name", "name"),
            ("followers", "followers"),
            ("is_blue_verified", "isBlueVerified"),
        ] {
            copy(&mut au, a, to, from);
        }
        o.insert("author".into(), Value::Object(au));
    }
    if depth == 0 {
        for (to, from) in [("quoted", "quoted_tweet"), ("retweeted", "retweeted_tweet")] {
            if let Some(q) = t.get(from).filter(|q| q.is_object()) {
                o.insert(to.into(), compact_tweet(q, 1));
            }
        }
    }
    Value::Object(o)
}

fn compact_user(u: &Value) -> Value {
    let mut o = Map::new();
    for (to, from) in [
        ("id", "id"),
        ("user_name", "userName"),
        ("name", "name"),
        ("location", "location"),
        ("followers", "followers"),
        ("following", "following"),
        ("is_blue_verified", "isBlueVerified"),
    ] {
        copy(&mut o, u, to, from);
    }
    if let Some(d) = u.get("description").and_then(Value::as_str) {
        o.insert(
            "description".into(),
            json!(d.chars().take(600).collect::<String>()),
        );
    }
    Value::Object(o)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn compacts_tweets() {
        let t = json!({"id":"1","text":"hi","createdAt":"Tue","likeCount":3,"author":{"userName":"a","name":"A","followers":9,"bio":"x"},
                       "quoted_tweet":{"id":"0","text":"q","quoted_tweet":{"id":"-1"}},"entities":{"big":true}});
        let c = compact_tweet(&t, 0);
        assert_eq!(c["metrics"]["likes"], 3);
        assert_eq!(
            c["author"],
            json!({"user_name":"a","name":"A","followers":9})
        );
        assert_eq!(c["quoted"]["text"], "q");
        assert!(c["quoted"].get("quoted").is_none() && c.get("entities").is_none());
    }

    #[test]
    fn keys_from_config_or_env() {
        let k = XKeys::resolve(Some(" k1 ".into()), Some("".into()));
        assert_eq!(k.twitterapi.as_deref(), Some("k1"));
        assert!(k.tweets_ready());
    }
}

fn retry_wait(header: &str, body: &str) -> Duration {
    if let Ok(n) = header.trim().parse::<u64>() {
        if n > 0 {
            return Duration::from_secs(n);
        }
    }
    let lower = body.to_lowercase();
    if let Some((_, tail)) = lower.split_once("every ") {
        let mut words = tail.split_whitespace();
        if let (Some(n), Some(unit)) = (
            words.next().and_then(|n| n.parse::<u64>().ok()),
            words.next(),
        ) {
            if n > 0 {
                return Duration::from_secs(n.saturating_mul(if unit.starts_with("minute") {
                    60
                } else {
                    1
                }));
            }
        }
    }
    Duration::from_secs(5)
}

fn username(raw: &str) -> String {
    let raw = raw.trim().trim_start_matches('@');
    if let Ok(u) = url::Url::parse(raw) {
        if u.host_str().is_some() {
            return u
                .path()
                .trim_matches('/')
                .split('/')
                .next()
                .unwrap_or("")
                .into();
        }
    }
    raw.trim_matches(['/', ' ']).into()
}

fn tweet_id(id: &str, raw_url: &str) -> String {
    if !id.trim().is_empty() {
        return id.trim().into();
    }
    let lower = raw_url.to_lowercase();
    for marker in ["/status/", "/statuses/"] {
        if let Some((_, tail)) = lower.split_once(marker) {
            return tail.chars().take_while(char::is_ascii_digit).collect();
        }
    }
    String::new()
}

/// Standalone lookups keep the Go field names; parallel_search keeps its existing compact shape.
fn lookup_user(u: &Value) -> Value {
    let mut out = Map::new();
    for (to, from) in [
        ("id", "id"),
        ("user_name", "userName"),
        ("name", "name"),
        ("url", "url"),
        ("location", "location"),
        ("created_at", "createdAt"),
        ("followers", "followers"),
        ("following", "following"),
        ("tweets", "tweets"),
        ("listed", "listed"),
        ("statuses_count", "statusesCount"),
        ("media_count", "mediaCount"),
        ("is_verified", "isVerified"),
        ("is_blue_verified", "isBlueVerified"),
        ("verified_type", "verifiedType"),
        ("profile_picture", "profilePicture"),
    ] {
        copy(&mut out, u, to, from);
    }
    if let Some(s) = u["description"].as_str() {
        out.insert("description".into(), json!(cut(s, 600)));
    }
    Value::Object(out)
}

fn lookup_tweet(t: &Value, depth: u8) -> Value {
    if !t.is_object() {
        return Value::Null;
    }
    let mut out = Map::new();
    for (to, from) in [
        ("id", "id"),
        ("url", "url"),
        ("twitter_url", "twitterUrl"),
        ("text", "text"),
        ("created_at", "createdAt"),
        ("lang", "lang"),
        ("source", "source"),
    ] {
        if let Some(v) = t.get(from).filter(|v| !v.is_null()) {
            let s = v
                .as_str()
                .map(str::to_string)
                .unwrap_or_else(|| v.to_string())
                .trim()
                .to_string();
            if !s.is_empty() {
                out.insert(
                    to.into(),
                    json!(if to == "text" { cut(&s, 1600) } else { s }),
                );
            }
        }
    }
    for (to, from) in [
        ("is_reply", "isReply"),
        ("in_reply_to_id", "inReplyToId"),
        ("in_reply_to_user_id", "inReplyToUserId"),
        ("conversation_id", "conversationId"),
    ] {
        copy(&mut out, t, to, from);
    }
    let mut metrics = Map::new();
    for (to, from) in [
        ("retweets", "retweetCount"),
        ("replies", "replyCount"),
        ("likes", "likeCount"),
        ("quotes", "quoteCount"),
        ("views", "viewCount"),
        ("bookmarks", "bookmarkCount"),
    ] {
        copy(&mut metrics, t, to, from);
    }
    if !metrics.is_empty() {
        out.insert("metrics".into(), json!(metrics));
    }
    let user = lookup_user(&t["author"]);
    if user.as_object().is_some_and(|m| !m.is_empty()) {
        out.insert("author".into(), user);
    }
    for (field, source, keys, max) in [
        (
            "media",
            &t["media"],
            vec!["type", "url", "expanded_url", "video_url"],
            8,
        ),
        (
            "expanded_urls",
            &t["entities"]["urls"],
            vec!["url", "expanded_url", "display_url"],
            100,
        ),
    ] {
        let items: Vec<_> = source
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|v| {
                let mut m = Map::new();
                for k in &keys {
                    copy(&mut m, v, k, k);
                }
                if m.is_empty() {
                    None
                } else {
                    Some(json!(m))
                }
            })
            .take(max)
            .collect();
        if !items.is_empty() {
            out.insert(field.into(), json!(items));
        }
    }
    if depth == 0 {
        if let Some(t) = t.get("quoted_tweet").filter(|t| t.is_object()) {
            out.insert("quoted_tweet".into(), lookup_tweet(t, 1));
        }
    }
    json!(out)
}

impl XSearch {
    fn lookup_pages(
        &self,
        api: &Api,
        path: &str,
        base: &[(&str, &str)],
        users: bool,
        pages: usize,
        deadline: Instant,
    ) -> Result<Value, String> {
        let mut cursor = String::new();
        let mut has_more = false;
        let mut done = 0;
        let mut items = Vec::new();
        let mut seen = std::collections::HashSet::new();
        for _ in 0..pages {
            let mut q = base.to_vec();
            if !cursor.is_empty() {
                q.push(("cursor", &cursor));
            }
            let v = self.get_until(api, path, &q, deadline)?;
            done += 1;
            for t in v
                .get(if users { "users" } else { "tweets" })
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
            {
                let c = if users {
                    lookup_user(t)
                } else {
                    lookup_tweet(t, 0)
                };
                let id = c["id"].as_str().map(str::to_string).unwrap_or_else(|| {
                    if c["id"].is_number() {
                        c["id"].to_string()
                    } else {
                        String::new()
                    }
                });
                if c.as_object().is_some_and(|m| !m.is_empty())
                    && (id.is_empty() || seen.insert(id))
                {
                    items.push(c);
                }
            }
            has_more = v
                .get(match api {
                    Api::TwitterApi => "has_next_page",
                    Api::GetXApi => "has_more",
                })
                .is_some_and(|v| {
                    v.as_bool().unwrap_or_else(|| {
                        v.as_str().is_some_and(|s| s.eq_ignore_ascii_case("true"))
                    })
                });
            let next = v
                .get("next_cursor")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            let repeated = next == cursor;
            cursor = next;
            if !has_more || cursor.is_empty() || repeated {
                break;
            }
        }
        Ok(
            json!({"pages":done,if users {"user_count"} else {"tweet_count"}:items.len(),"has_more":has_more,"next_cursor":cursor,if users {"users"} else {"tweets"}:items}),
        )
    }

    pub fn tool(&self, name: &str, a: &Value) -> Result<Value, String> {
        let api = if name == "x_advanced_search" {
            Api::TwitterApi
        } else {
            Api::GetXApi
        };
        match api {
            Api::TwitterApi if self.keys.twitterapi.is_none() => {
                return Err("TwitterAPI.io is not configured".into())
            }
            Api::GetXApi if self.keys.getxapi.is_none() => {
                return Err("GetXAPI is not configured".into())
            }
            _ => {}
        }
        let deadline = Instant::now() + self.timeout;
        let pages = positive(
            a,
            "max_pages",
            if matches!(api, Api::TwitterApi) { 1 } else { 2 },
            5,
        );
        match name {
            "x_get_tweet" => {
                let id = tweet_id(string(a, "id"), string(a, "url"));
                if id.is_empty() {
                    return Err("x_get_tweet requires id or tweet url".into());
                }
                let v = json!(self.get(&api, "/twitter/tweet/detail", &[("id", &id)])?);
                Ok(
                    json!({"id":id,"tweet":lookup_tweet(v.get("data").filter(|v|!v.is_null()).unwrap_or(&v),0)}),
                )
            }
            "x_user_info" => {
                let user = username(required(a, "user_name")?);
                if user.is_empty() {
                    return Err("x_user_info requires user_name".into());
                }
                let v = json!(self.get(&api, "/twitter/user/info", &[("userName", &user)])?);
                Ok(json!({"user":lookup_user(v.get("data").filter(|v|!v.is_null()).unwrap_or(&v))}))
            }
            "x_user_tweets" => {
                let user = username(string(a, "user_name"));
                let id = string(a, "user_id");
                if user.is_empty() && id.is_empty() {
                    return Err("x_user_tweets requires user_name or user_id".into());
                }
                let replies = a["include_replies"].as_bool().unwrap_or(false);
                let q = if !id.is_empty() {
                    ("userId", id)
                } else {
                    ("userName", user.as_str())
                };
                let mut v = self.lookup_pages(
                    &api,
                    if replies {
                        "/twitter/user/tweets_and_replies"
                    } else {
                        "/twitter/user/tweets"
                    },
                    &[q],
                    false,
                    pages,
                    deadline,
                )?;
                v["user_name"] = json!(user);
                v["user_id"] = json!(id);
                v["include_replies"] = json!(replies);
                Ok(v)
            }
            "x_search_users" => {
                let query = required(a, "query")?;
                let mut v = self.lookup_pages(
                    &api,
                    "/twitter/user/search",
                    &[("q", query)],
                    true,
                    pages,
                    deadline,
                )?;
                v["query"] = json!(query);
                Ok(v)
            }
            "x_search_tweets" | "x_advanced_search" => {
                let queries = inputs(a, "query", "queries", 5, true)?;
                let order_key = if matches!(api, Api::TwitterApi) {
                    "query_type"
                } else {
                    "product"
                };
                let order = if string(a, order_key).eq_ignore_ascii_case("top") {
                    "Top"
                } else {
                    "Latest"
                };
                let results = batch(&queries, 5, |query| {
                    let base = if matches!(api, Api::TwitterApi) {
                        vec![("query", query.as_str()), ("queryType", order)]
                    } else {
                        vec![("q", query.as_str()), ("product", order)]
                    };
                    let mut v = match self.lookup_pages(
                        &api,
                        "/twitter/tweet/advanced_search",
                        &base,
                        false,
                        pages,
                        deadline,
                    ) {
                        Ok(v) => v,
                        Err(e) => {
                            json!({"query":query,order_key:order,"pages":0,"tweet_count":0,"has_more":false,"error":e})
                        }
                    };
                    v["query"] = json!(query);
                    v[order_key] = json!(order);
                    v
                });
                let ok = results.iter().filter(|r| r.get("error").is_none()).count();
                if ok == 0 {
                    return Err(format!(
                        "{name} failed for all queries: {}",
                        results
                            .iter()
                            .filter_map(|r| r["error"].as_str())
                            .collect::<Vec<_>>()
                            .join("; ")
                    ));
                }
                let count: u64 = results
                    .iter()
                    .filter_map(|r| r["tweet_count"].as_u64())
                    .sum();
                let mut out = json!({"queries":queries,order_key:order,"max_pages":pages,"success_count":ok,"tweet_count":count,"result_sets":results});
                if matches!(api, Api::TwitterApi) {
                    out["note"]=json!("twitterapi.io cursor pagination used; backend waits on 429 rate limits and retries");
                }
                Ok(out)
            }
            _ => Err(format!("unknown X tool {name}")),
        }
    }
}

#[cfg(test)]
mod lookup_tests {
    use super::*;
    #[test]
    fn normalizes_users_ids_and_retry_hints() {
        assert_eq!(username(" @alice "), "alice");
        assert_eq!(username("https://x.com/alice/status/1"), "alice");
        assert_eq!(tweet_id("", "https://x.com/a/STATUSES/123?x=1"), "123");
        assert_eq!(tweet_id(" 42 ", "bad"), "42");
        assert_eq!(
            retry_wait("", r#"{"message":"one request every 2 minutes"}"#),
            Duration::from_secs(120)
        );
        assert_eq!(retry_wait("3", "every 2 minutes"), Duration::from_secs(3));
    }
    #[test]
    fn go_lookup_shapes_and_caps() {
        let t = lookup_tweet(
            &json!({"id":"1","text":"я".repeat(2000),"bookmarks":99,"bookmarkCount":5,"author":{"description":"a".repeat(700)},"entities":{"urls":[{"expanded_url":"https://example.com"}]},"quoted_tweet":{"id":"2","quoted_tweet":{"id":"3"}}}),
            0,
        );
        assert!(t["text"].as_str().unwrap().starts_with(&"я".repeat(1600)));
        assert_eq!(t["metrics"]["bookmarks"], 5);
        assert_eq!(t["expanded_urls"][0]["expanded_url"], "https://example.com");
        assert!(t["quoted_tweet"].get("quoted_tweet").is_none());
    }
}
