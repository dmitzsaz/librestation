//! A deliberately finite curl argv interpreter. No process, files or environment expansion.
use super::*;
use base64::Engine;
use std::io::Read;
use ureq::ResponseExt;
use url::Url;

const OUTPUT_LIMIT: usize = 2 << 20;
const BOUNDARY: &str = "librestation-curl-form-boundary";

#[derive(Default, Debug)]
struct Request {
    urls: Vec<Url>,
    method: Option<String>,
    head: bool,
    include: bool,
    follow: bool,
    max_redirects: u32,
    fail: bool,
    fail_body: bool,
    get: bool,
    headers: Vec<(String, String)>,
    data: Vec<String>,
    json_data: bool,
    form: Vec<(String, String)>,
    query: Vec<String>,
    timeout: Option<Duration>,
    connect_timeout: Option<Duration>,
    retries: u32,
    retry_delay: Duration,
    retry_max_time: Option<Duration>,
    retry_all: bool,
    retry_refused: bool,
    write_out: String,
}

fn url(raw: &str) -> Result<Url, String> {
    if raw.is_empty() || raw.starts_with('@') || raw.chars().any(|c| c <= ' ' || c == '\u{7f}') {
        return Err("curl URL contains whitespace/control characters or a file reference".into());
    }
    let head = raw.split(['/', '?', '#']).next().unwrap_or(raw);
    let raw = if head.ends_with(':') {
        raw.to_string()
    } else {
        format!("http://{raw}")
    };
    let u = Url::parse(&raw).map_err(|_| "invalid curl URL")?;
    if !matches!(u.scheme(), "http" | "https") || u.host_str().is_none() {
        return Err("curl URL uses blocked scheme; only http/https are allowed".into());
    }
    Ok(u)
}

fn seconds(s: &str) -> Result<Duration, String> {
    let n: f64 = s.parse().map_err(|_| "invalid curl timeout")?;
    if !n.is_finite() || n < 0.0 {
        return Err("curl timeout must be nonnegative".into());
    }
    Ok(Duration::from_secs_f64(n.min(120.0)))
}

fn literal(s: &str) -> Result<(), String> {
    if s.trim_start().starts_with('@') {
        return Err("curl local file input is blocked; pass content itself".into());
    }
    Ok(())
}

fn named(s: &str) -> Result<String, String> {
    if let Some((name, value)) = s.split_once('=') {
        Ok(if name.is_empty() {
            encode(value)
        } else {
            format!("{name}={}", encode(value))
        })
    } else if s.contains('@') {
        Err("curl local file input is blocked; use name=content".into())
    } else {
        Ok(encode(s))
    }
}

// The allowlist is intentionally smaller than desktop curl: unsupported transport flags
// must fail explicitly, rather than appear to weaken TLS or change routing.
fn takes_value(name: &str) -> Result<bool, String> {
    match name {
        "--head"|"--include"|"--show-headers"|"--location"|"--fail"|"--fail-with-body"|"--get"|"--silent"|"--show-error"|"--compressed"|"--globoff"|"--no-buffer"|"--no-progress-meter"|"--ipv4"|"--basic"|"--retry-all-errors"|"--retry-connrefused"|"--no-location"|"--no-include"|"--no-fail" => Ok(false),
        "--request"|"--header"|"--data"|"--data-ascii"|"--data-binary"|"--data-raw"|"--data-urlencode"|"--url-query"|"--json"|"--form"|"--form-string"|"--cookie"|"--user"|"--oauth2-bearer"|"--user-agent"|"--referer"|"--range"|"--max-time"|"--connect-timeout"|"--max-redirs"|"--retry"|"--retry-delay"|"--retry-max-time"|"--write-out"|"--url" => Ok(true),
        _ => Err(format!("curl option {name} is unsupported or blocked; only literal HTTP request options are allowed")),
    }
}

fn short(c: char) -> Result<&'static str, String> {
    match c {
        'I' => Ok("--head"),
        'i' => Ok("--include"),
        'L' => Ok("--location"),
        'f' => Ok("--fail"),
        'G' => Ok("--get"),
        's' => Ok("--silent"),
        'S' => Ok("--show-error"),
        'g' => Ok("--globoff"),
        'N' => Ok("--no-buffer"),
        '4' => Ok("--ipv4"),
        'X' => Ok("--request"),
        'H' => Ok("--header"),
        'd' => Ok("--data"),
        'F' => Ok("--form"),
        'b' => Ok("--cookie"),
        'u' => Ok("--user"),
        'A' => Ok("--user-agent"),
        'e' => Ok("--referer"),
        'r' => Ok("--range"),
        'm' => Ok("--max-time"),
        'w' => Ok("--write-out"),
        _ => Err(format!("curl option -{c} is unsupported or blocked")),
    }
}

impl Request {
    fn apply(&mut self, name: &str, v: &str) -> Result<(), String> {
        let header = |r: &mut Self, k: &str, v: &str| {
            r.headers.push((k.into(), v.into()));
        };
        match name {
            "--url" => self.urls.push(url(v)?),
            "--head" => self.head = true,
            "--include" | "--show-headers" => self.include = true,
            "--location" => self.follow = true,
            "--no-location" => self.follow = false,
            "--no-include" => self.include = false,
            "--no-fail" => self.fail = false,
            "--fail" => self.fail = true,
            "--fail-with-body" => {
                self.fail = true;
                self.fail_body = true;
            }
            "--get" => self.get = true,
            "--request" => self.method = Some(v.into()),
            "--header" => {
                literal(v)?;
                let (k, value) = v
                    .split_once(':')
                    .or_else(|| v.strip_suffix(';').map(|k| (k, "")))
                    .ok_or("curl header must be Name: value")?;
                header(self, k.trim(), value.trim());
            }
            "--data" | "--data-ascii" | "--data-binary" | "--data-raw" | "--json" => {
                if name != "--data-raw" {
                    literal(v)?;
                }
                self.json_data |= name == "--json";
                self.data
                    .push(if matches!(name, "--data" | "--data-ascii") {
                        v.replace(['\r', '\n'], "")
                    } else {
                        v.into()
                    });
            }
            "--data-urlencode" => self.data.push(named(v)?),
            "--url-query" => self.query.push(if let Some(v) = v.strip_prefix('+') {
                v.into()
            } else {
                named(v)?
            }),
            "--form" | "--form-string" => {
                if name == "--form" && (v.contains("=@") || v.contains("=<") || v.contains(';')) {
                    return Err("curl file or multipart attributes are unsupported; use --form-string for literal text".into());
                }
                let (k, value) = v.split_once('=').ok_or("curl form requires name=content")?;
                if k.contains(['\r', '\n', '"']) {
                    return Err("invalid curl form name".into());
                }
                self.form.push((k.into(), value.into()));
            }
            "--cookie" => {
                if !v.contains('=') {
                    return Err("curl cookie files are blocked; use name=value".into());
                }
                header(self, "Cookie", v);
            }
            "--user" => header(
                self,
                "Authorization",
                &format!(
                    "Basic {}",
                    base64::engine::general_purpose::STANDARD.encode(if v.contains(':') {
                        v.to_string()
                    } else {
                        format!("{v}:")
                    })
                ),
            ),
            "--oauth2-bearer" => header(self, "Authorization", &format!("Bearer {v}")),
            "--user-agent" => header(self, "User-Agent", v),
            "--referer" => header(self, "Referer", v),
            "--range" => header(self, "Range", &format!("bytes={v}")),
            "--max-time" => {
                let d = seconds(v)?;
                if !d.is_zero() {
                    self.timeout = Some(self.timeout.map(|x| x.min(d)).unwrap_or(d));
                }
            }
            "--connect-timeout" => {
                let d = seconds(v)?;
                self.connect_timeout = (!d.is_zero()).then_some(d);
            }
            "--max-redirs" => {
                self.max_redirects = v
                    .parse::<u32>()
                    .map_err(|_| "curl max-redirs must be 0-50")?
                    .min(50)
            }
            "--retry" => {
                self.retries = v
                    .parse::<u32>()
                    .map_err(|_| "invalid curl retry count")?
                    .min(10)
            }
            "--retry-delay" => self.retry_delay = seconds(v)?,
            "--retry-max-time" => {
                let d = seconds(v)?;
                self.retry_max_time = (!d.is_zero()).then_some(d);
            }
            "--retry-all-errors" => self.retry_all = true,
            "--retry-connrefused" => self.retry_refused = true,
            "--write-out" => {
                literal(v)?;
                render_format(v, &|_| String::new())?;
                self.write_out = v.into();
            }
            _ => {}
        }
        Ok(())
    }

    fn parse(args: &[String]) -> Result<Self, String> {
        if args.is_empty() || args.len() > 120 {
            return Err("curl requires 1-120 args".into());
        }
        for arg in args {
            if arg.trim().is_empty() || arg.len() > 8192 || arg.contains('\0') {
                return Err(
                    "curl args must be nonempty, at most 8192 bytes and contain no NUL".into(),
                );
            }
        }
        let mut r = Self {
            max_redirects: 50,
            ..Self::default()
        };
        let mut i = 0;
        while i < args.len() {
            let arg = &args[i];
            if arg == "-" || arg == "--" {
                return Err("curl stdin and -- are blocked".into());
            }
            if arg.starts_with("--") {
                let (name, inline) = arg
                    .split_once('=')
                    .map(|(k, v)| (k, Some(v)))
                    .unwrap_or((arg, None));
                let value = if takes_value(name)? {
                    match inline {
                        Some(v) => v,
                        None => {
                            i += 1;
                            args.get(i).ok_or("curl option requires value")?
                        }
                    }
                } else {
                    if inline.is_some() {
                        return Err("curl flag takes no value".into());
                    }
                    ""
                };
                r.apply(name, value)?;
            } else if let Some(cluster) = arg.strip_prefix('-') {
                for (pos, c) in cluster.char_indices() {
                    let name = short(c)?;
                    if takes_value(name)? {
                        let tail = &cluster[pos + c.len_utf8()..];
                        let value = if tail.is_empty() {
                            i += 1;
                            args.get(i).ok_or("curl option requires value")?
                        } else {
                            tail
                        };
                        r.apply(name, value)?;
                        break;
                    }
                    r.apply(name, "")?;
                }
            } else {
                r.urls.push(url(arg)?);
            }
            i += 1;
        }
        if r.urls.is_empty() {
            return Err("curl requires at least one http/https URL".into());
        }
        if !r.form.is_empty() && (!r.data.is_empty() || r.get) {
            return Err("curl form cannot be combined with data or --get".into());
        }
        Ok(r)
    }

    fn body(&self) -> String {
        if self.form.is_empty() {
            return self.data.join(if self.json_data { "" } else { "&" });
        }
        let mut out = String::new();
        for (name, value) in &self.form {
            out+=&format!("--{BOUNDARY}\r\nContent-Disposition: form-data; name=\"{name}\"\r\n\r\n{value}\r\n");
        }
        out + &format!("--{BOUNDARY}--\r\n")
    }
}

fn render_format(template: &str, value: &impl Fn(&str) -> String) -> Result<String, String> {
    if template.contains("%output{") {
        return Err("curl write-out cannot write files".into());
    }
    let mut out = String::new();
    let mut rest = template;
    while !rest.is_empty() {
        if let Some(s) = rest.strip_prefix("%{") {
            let (key, tail) = s.split_once('}').ok_or("invalid curl write-out variable")?;
            if ![
                "http_code",
                "response_code",
                "url_effective",
                "content_type",
                "size_download",
                "time_total",
                "exitcode",
                "errormsg",
            ]
            .contains(&key)
            {
                return Err(format!("unsupported curl write-out variable {key}"));
            }
            out += &value(key);
            rest = tail;
        } else if let Some(tail) = rest.strip_prefix("%%") {
            out.push('%');
            rest = tail;
        } else if let Some(tail) = rest.strip_prefix("\\n") {
            out.push('\n');
            rest = tail;
        } else if let Some(tail) = rest.strip_prefix("\\r") {
            out.push('\r');
            rest = tail;
        } else if let Some(tail) = rest.strip_prefix("\\t") {
            out.push('\t');
            rest = tail;
        } else {
            let c = rest.chars().next().unwrap();
            out.push(c);
            rest = &rest[c.len_utf8()..];
        }
    }
    Ok(out)
}

fn append(out: &mut Vec<u8>, bytes: &[u8], truncated: &mut bool) {
    let room = OUTPUT_LIMIT.saturating_sub(out.len());
    out.extend_from_slice(&bytes[..bytes.len().min(room)]);
    *truncated |= bytes.len() > room;
}

#[derive(Default)]
struct Fetched {
    status: u16,
    bytes: Vec<u8>,
    effective: String,
    content_type: String,
    over: bool,
    downloaded: usize,
    retry_after: Duration,
}

fn fetch(
    agent: &ureq::Agent,
    r: &Request,
    target: &Url,
    method: &str,
    deadline: Instant,
) -> Result<Fetched, String> {
    let mut request = ureq::http::Request::builder()
        .method(method)
        .uri(target.as_str());
    for (k, v) in &r.headers {
        request = request.header(k, v);
    }
    if !r
        .headers
        .iter()
        .any(|(k, _)| k.eq_ignore_ascii_case("Content-Type"))
    {
        if r.json_data {
            request = request.header("Content-Type", "application/json");
        } else if !r.form.is_empty() {
            request = request.header(
                "Content-Type",
                format!("multipart/form-data; boundary={BOUNDARY}"),
            );
        } else if !r.data.is_empty() && !r.get {
            request = request.header("Content-Type", "application/x-www-form-urlencoded");
        }
    }
    if r.json_data
        && !r
            .headers
            .iter()
            .any(|(k, _)| k.eq_ignore_ascii_case("Accept"))
    {
        request = request.header("Accept", "application/json");
    }
    let request = request
        .body(if r.get { String::new() } else { r.body() })
        .map_err(|e| e.to_string())?;
    let request = agent
        .configure_request(request)
        // Go direct curl strips proxy environment; keep that routing on the shared agent.
        .proxy(None)
        .timeout_global(Some(remaining(deadline)?))
        .timeout_connect(r.connect_timeout)
        .max_redirects(if r.follow { r.max_redirects } else { 0 })
        .max_redirects_will_error(r.follow)
        .http_status_as_error(false)
        .build();
    let mut response = agent.run(request).map_err(|e| e.to_string())?;
    let status = response.status().as_u16();
    let effective = response.get_uri().to_string();
    let content_type = response
        .headers()
        .get("content-type")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .to_string();
    let retry_after = response
        .headers()
        .get("retry-after")
        .and_then(|v| v.to_str().ok())
        .and_then(|s| s.parse::<u64>().ok())
        .map(Duration::from_secs)
        .unwrap_or_default();
    let mut bytes = Vec::new();
    if r.include || r.head {
        bytes.extend_from_slice(
            format!("{:?} {}\r\n", response.version(), response.status()).as_bytes(),
        );
        for (k, v) in response.headers() {
            bytes.extend_from_slice(format!("{k}: {}\r\n", v.to_str().unwrap_or("")).as_bytes());
        }
        bytes.extend_from_slice(b"\r\n");
    }
    let header_bytes = bytes.len();
    if !r.head {
        response
            .body_mut()
            .as_reader()
            .take(OUTPUT_LIMIT as u64 + 1)
            .read_to_end(&mut bytes)
            .map_err(|e| e.to_string())?;
    }
    let over = bytes.len() > OUTPUT_LIMIT;
    let downloaded = bytes.len() - header_bytes;
    Ok(Fetched {
        status,
        bytes,
        effective,
        content_type,
        over,
        downloaded,
        retry_after,
    })
}

fn should_retry(result: &Result<Fetched, String>, request: &Request) -> bool {
    match result {
        Ok(r) => {
            (request.retry_all && request.fail && r.status >= 400)
                || [408, 429, 500, 502, 503, 504].contains(&r.status)
        }
        Err(e) => {
            request.retry_all
                || (request.retry_refused && e.to_lowercase().contains("connection refused"))
                || e.contains("timeout")
                || e.contains("timed out")
        }
    }
}

pub(super) fn run(agent: &ureq::Agent, a: &Value, timeout: Duration) -> Result<Value, String> {
    let args: Vec<String> = serde_json::from_value(a["args"].clone())
        .map_err(|_| "curl requires args as an argv array of strings")?;
    let r = Request::parse(&args)?;
    let start = Instant::now();
    let deadline = start + timeout.min(r.timeout.unwrap_or(timeout));
    let mut stdout = Vec::new();
    let mut stderr = String::new();
    let mut truncated = false;
    let mut exit_code = 0;
    for target in &r.urls {
        let transfer_start = Instant::now();
        exit_code = 0;
        let mut target = target.clone();
        let mut query = r.query.clone();
        if r.get && !r.data.is_empty() {
            query.push(r.body());
        }
        if !query.is_empty() {
            let q = target
                .query()
                .filter(|s| !s.is_empty())
                .map(|s| format!("{s}&{}", query.join("&")))
                .unwrap_or_else(|| query.join("&"));
            target.set_query(Some(&q));
        }
        let method = r.method.as_deref().unwrap_or(if r.head {
            "HEAD"
        } else if r.get || (r.data.is_empty() && r.form.is_empty()) {
            "GET"
        } else {
            "POST"
        });
        let mut status = 0;
        let mut effective = target.to_string();
        let mut content_type = String::new();
        let mut size = 0;
        for attempt in 0..=r.retries {
            let result = fetch(agent, &r, &target, method, deadline);
            let retry = attempt < r.retries && should_retry(&result, &r);
            if retry {
                let delay = if r.retry_delay.is_zero() {
                    Duration::from_secs(1u64 << attempt.min(6))
                } else {
                    r.retry_delay
                };
                let delay = result
                    .as_ref()
                    .map(|r| r.retry_after.max(delay))
                    .unwrap_or(delay);
                let in_time = r
                    .retry_max_time
                    .is_none_or(|max| transfer_start.elapsed() + delay < max);
                if in_time && remaining(deadline).is_ok_and(|time| delay < time) {
                    std::thread::sleep(delay);
                    continue;
                }
            }
            match result {
                Ok(response) => {
                    status = response.status;
                    effective = response.effective;
                    content_type = response.content_type;
                    size = response.downloaded;
                    truncated |= response.over;
                    if !(r.fail && status >= 400 && !r.fail_body) {
                        append(&mut stdout, &response.bytes, &mut truncated);
                    }
                    if r.fail && status >= 400 {
                        exit_code = 22;
                        stderr = format!("HTTP {status}");
                    }
                }
                Err(e) => {
                    exit_code = if Instant::now() >= deadline { 28 } else { 7 };
                    stderr = e;
                }
            }
            break;
        }
        let format = render_format(&r.write_out, &|key| match key {
            "http_code" | "response_code" => format!("{status:03}"),
            "url_effective" => effective.clone(),
            "content_type" => content_type.clone(),
            "size_download" => size.to_string(),
            "time_total" => format!("{:.6}", transfer_start.elapsed().as_secs_f64()),
            "exitcode" => exit_code.to_string(),
            "errormsg" if exit_code != 0 => stderr.clone(),
            _ => String::new(),
        })?;
        append(&mut stdout, format.as_bytes(), &mut truncated);
        if Instant::now() >= deadline {
            break;
        }
    }
    let mut command = vec![
        "curl".to_string(),
        "-q".into(),
        "--proto".into(),
        "=http,https".into(),
        "--proto-redir".into(),
        "=http,https".into(),
    ];
    command.extend(args);
    let text = String::from_utf8_lossy(&stdout);
    let text = text.trim();
    truncated |= text.chars().count() > 12000;
    let mut out = json!({"command":command,"stdout":cut(text,12000),"stderr":cut(stderr.trim(),12000),"stdout_truncated":truncated,"stderr_truncated":false});
    if exit_code != 0 {
        out["exit_code"] = json!(exit_code);
        out["error"] = json!(format!("curl exited with code {exit_code}"));
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    fn parse(a: &[&str]) -> Result<Request, String> {
        Request::parse(&a.iter().map(|s| s.to_string()).collect::<Vec<_>>())
    }
    #[test]
    fn curl_clusters_data_forms_and_formats() {
        let r = parse(&[
            "-sSLXPOST",
            "-HAccept: application/json",
            "--data-urlencode",
            "q=hello мир",
            "example.com/api",
        ])
        .unwrap();
        assert!(r.follow);
        assert_eq!(r.method.as_deref(), Some("POST"));
        assert_eq!(r.body(), "q=hello%20%D0%BC%D0%B8%D1%80");
        let r = parse(&["--form-string", "a=@literal", "https://example.com"]).unwrap();
        assert!(r.body().contains("@literal"));
        assert_eq!(
            render_format("%{http_code}\\n%%", &|_| "200".into()).unwrap(),
            "200\n%"
        );
    }
    #[test]
    fn retries_only_failures_and_caps_bytes() {
        let request = Request {
            retry_all: true,
            fail: true,
            ..Request::default()
        };
        assert!(!should_retry(
            &Ok(Fetched {
                status: 200,
                ..Fetched::default()
            }),
            &request
        ));
        assert!(should_retry(
            &Ok(Fetched {
                status: 503,
                ..Fetched::default()
            }),
            &Request::default()
        ));
        assert!(!should_retry(
            &Ok(Fetched {
                status: 404,
                ..Fetched::default()
            }),
            &Request::default()
        ));
        let mut bytes = Vec::new();
        let mut truncated = false;
        append(&mut bytes, &vec![b'a'; OUTPUT_LIMIT + 5], &mut truncated);
        assert_eq!(bytes.len(), OUTPUT_LIMIT);
        assert!(truncated);
        let mut request = Request {
            retry_refused: true,
            fail: true,
            ..Request::default()
        };
        let missing = Fetched {
            status: 404,
            ..Fetched::default()
        };
        assert!(!should_retry(&Ok(missing), &request));
        let refused = Err("io: Connection refused".into());
        assert!(should_retry(&refused, &request));
        request.retry_refused = false;
        assert!(!should_retry(&refused, &request));
        assert!(parse(&[
            "--retry-delay",
            "0",
            "--max-time",
            "0",
            "https://example.com"
        ])
        .is_ok());
    }
    #[test]
    fn retry_max_time_stops_only_retries_and_each_url_has_its_own_error() {
        let long = "x".repeat(13000);
        let url =
            crate::tools::tests::serve(vec![(503, "".into()), (200, "ok".into()), (200, long)]);
        let agent = crate::net::agent(None, Duration::from_secs(5)).unwrap();
        let format = "[%{exitcode} %{errormsg}]";
        let args = json!({"args": ["--fail", "--retry", "1", "--retry-max-time", "0.01", "-w", format, url, url, url]});
        let out = run(&agent, &args, Duration::from_secs(5)).unwrap();
        let stdout = out["stdout"].as_str().unwrap();
        assert!(stdout.starts_with("[22 HTTP 503]ok[0 ]xxx"));
        assert_eq!(out["stdout_truncated"], true);
    }
    #[test]
    fn rejects_files_environment_routing_and_unknown_options() {
        for args in [
            vec!["file:///etc/passwd"],
            vec!["-o", "/tmp/out"],
            vec!["--config=x"],
            vec!["--variable", "%HOME"],
            vec!["--data-binary", "@/etc/passwd"],
            vec!["--data-urlencode", "x@/etc/passwd"],
            vec!["--proxy", "http://localhost"],
            vec!["--next"],
            vec!["-F", "file=@/etc/passwd"],
            vec!["-F", "a=b;headers=@/etc/passwd"],
            vec!["-w", "%output{/tmp/file}"],
            vec!["-b", "/tmp/cookies"],
            vec!["--insecure"],
            vec!["-sSo", "x"],
            vec!["--future-flag"],
        ] {
            let mut args = args;
            args.push("https://example.com");
            assert!(parse(&args).is_err(), "{args:?}");
        }
        assert!(parse(&["--data-raw", "@literal", "https://example.com"]).is_ok());
        assert!(parse(&["-H", "x:\0", "https://example.com"]).is_err());
        assert!(seconds("NaN").is_err());
        assert!(url("example.com/r?to=https://a.com").is_ok());
    }
}
