//! OAuth for a headless, public MCP client. The user completes consent on
//! another device and pastes the full redirect URL into lsctl over SSH.
use super::{agent, http_url, transport, valid_token, Auth, Result, Server, Store};
use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine};
use ring::{
    digest,
    rand::{SecureRandom, SystemRandom},
};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::time::{SystemTime, UNIX_EPOCH};
use url::{Host, Url};

pub const REDIRECT: &str = "http://127.0.0.1:8765/callback";
const LOGIN: &str = "OAuth login required (lsctl mcp login NAME)";

#[derive(Clone, PartialEq, Serialize, Deserialize)]
pub struct Grant {
    resource: String,
    client_id: String,
    token_endpoint: String,
    access_token: String,
    refresh_token: Option<String>,
    expires_at: Option<u64>,
    /// Changes on login, not on token rotation.
    #[serde(default)]
    pub(super) login: String,
}

fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

fn loopback(url: &Url) -> bool {
    match url.host() {
        Some(Host::Domain("localhost")) => true,
        Some(Host::Ipv4(ip)) => ip.is_loopback(),
        Some(Host::Ipv6(ip)) => ip.is_loopback(),
        _ => false,
    }
}

pub(super) fn validate_url(url: &Url) -> Result<()> {
    if url.scheme() != "https" && !loopback(url) {
        return Err("OAuth requires HTTPS (except loopback)".into());
    }
    Ok(())
}

fn secure_url(s: &str) -> Result<Url> {
    let url = http_url(s)?;
    validate_url(&url)?;
    Ok(url)
}

fn random() -> Result<String> {
    let mut bytes = [0; 32];
    SystemRandom::new()
        .fill(&mut bytes)
        .map_err(|_| "random source unavailable")?;
    Ok(URL_SAFE_NO_PAD.encode(bytes))
}

fn field<'a>(v: &'a Value, key: &str) -> Result<&'a str> {
    v[key]
        .as_str()
        .filter(|s| !s.is_empty())
        .ok_or_else(|| format!("OAuth response missing {key}"))
}

fn response(mut r: ureq::http::Response<ureq::Body>) -> Result<Value> {
    if !r.status().is_success() {
        return Err(format!("OAuth HTTP {}", r.status().as_u16()));
    }
    r.body_mut()
        .with_config()
        .limit(256 << 10)
        .read_json()
        .map_err(|_| "invalid OAuth response".into())
}

fn metadata(http: &ureq::Agent, candidates: Vec<Url>) -> Result<Value> {
    let mut last = String::new();
    for url in candidates {
        match http
            .get(url.as_str())
            .call()
            .map_err(transport)
            .and_then(response)
        {
            Ok(v) => return Ok(v),
            Err(e) => last = e,
        }
    }
    Err(format!("OAuth metadata unavailable ({last})"))
}

fn well_known(base: &Url, kind: &str, path: &str) -> Url {
    let mut url = base.clone();
    url.set_query(None);
    url.set_path(&format!("/.well-known/{kind}{path}"));
    url
}

fn challenge_param<'a>(s: &'a str, key: &str) -> Option<&'a str> {
    let value = s.split_once(&format!("{key}="))?.1;
    match value.strip_prefix('"') {
        Some(q) => Some(q.split_once('"')?.0),
        None => value.split([',', ' ']).next(),
    }
}

struct Metadata {
    resource: String,
    issuer: String,
    authorization: Url,
    token: String,
    registration: Option<String>,
    refresh: bool,
    scope: Option<String>,
}

fn discover(http: &ureq::Agent, endpoint: &Url) -> Result<Metadata> {
    // RFC 9728: prefer a resource_metadata challenge, then try the well-known
    // path for this resource and finally the origin-wide metadata.
    let challenge = http
        .get(endpoint.as_str())
        .header("Accept", "text/event-stream")
        .call()
        .ok()
        .and_then(|r| {
            r.headers()
                .get("www-authenticate")?
                .to_str()
                .ok()
                .map(str::to_owned)
        })
        .unwrap_or_default();
    let mut urls = vec![];
    if let Some(link) = challenge_param(&challenge, "resource_metadata") {
        urls.push(secure_url(link)?);
    }
    let path = endpoint.path().trim_end_matches('/');
    if !path.is_empty() {
        urls.push(well_known(endpoint, "oauth-protected-resource", path));
    }
    urls.push(well_known(endpoint, "oauth-protected-resource", ""));
    urls.dedup();
    let protected = metadata(http, urls)?;
    let resource = field(&protected, "resource")?;
    let audience = secure_url(resource)?;
    if !matches_resource(&audience, endpoint) {
        return Err("OAuth resource does not match the MCP endpoint".into());
    }
    let issuer = protected["authorization_servers"][0]
        .as_str()
        .ok_or("no OAuth authorization server")?;
    let base = secure_url(issuer)?;
    if base.query().is_some() {
        return Err("invalid OAuth issuer".into());
    }
    let path = base.path().trim_end_matches('/');
    let mut urls = vec![
        well_known(&base, "oauth-authorization-server", path),
        well_known(&base, "openid-configuration", path),
    ];
    if !path.is_empty() {
        let mut oidc = base.clone();
        oidc.set_path(&format!("{path}/.well-known/openid-configuration"));
        urls.push(oidc);
    }
    let meta = metadata(http, urls)?;
    if field(&meta, "issuer")? != issuer {
        return Err("OAuth issuer mismatch".into());
    }
    if !meta["code_challenge_methods_supported"]
        .as_array()
        .is_some_and(|a| a.iter().any(|m| m == "S256"))
    {
        return Err("OAuth server does not advertise PKCE S256".into());
    }
    Ok(Metadata {
        resource: resource.into(),
        issuer: issuer.into(),
        authorization: secure_url(field(&meta, "authorization_endpoint")?)?,
        token: secure_url(field(&meta, "token_endpoint")?)?.into(),
        registration: meta["registration_endpoint"].as_str().map(str::to_owned),
        refresh: meta["grant_types_supported"]
            .as_array()
            .is_none_or(|a| a.iter().any(|g| g == "refresh_token")),
        scope: challenge_param(&challenge, "scope").map(str::to_owned),
    })
}

pub struct Login {
    pub authorization_url: Url,
    issuer: String,
    redirect: Url,
    verifier: String,
    state: String,
    grant: Grant,
    http: ureq::Agent,
}

impl Login {
    pub fn start(
        server: &Server,
        client_id: Option<&str>,
        redirect: &str,
        scope: Option<&str>,
    ) -> Result<Self> {
        let endpoint = secure_url(&server.url)?;
        let redirect = secure_url(redirect)?;
        if !loopback(&redirect) || redirect.query().is_some() {
            return Err("use a loopback redirect URI without a query".into());
        }
        let http = agent(server.timeout());
        let meta = discover(&http, &endpoint)?;
        let client_id = match client_id {
            Some(id) if !id.is_empty() => id.to_owned(),
            Some(_) => return Err("empty OAuth client ID".into()),
            None => {
                let url = secure_url(
                    meta.registration
                        .as_deref()
                        .ok_or("no OAuth registration endpoint, supply --client-id")?,
                )?;
                let mut grants = vec!["authorization_code"];
                if meta.refresh {
                    grants.push("refresh_token");
                }
                let registered = response(
                    http.post(url.as_str())
                        .send_json(json!({
                            "client_name":"LibreStation",
                            "redirect_uris":[redirect.as_str()],
                            "grant_types":grants,
                            "response_types":["code"],
                            "token_endpoint_auth_method":"none"
                        }))
                        .map_err(transport)?,
                )?;
                if registered["token_endpoint_auth_method"]
                    .as_str()
                    .is_some_and(|m| m != "none")
                {
                    return Err(
                        "OAuth requires a public client (token_endpoint_auth_method=none)".into(),
                    );
                }
                field(&registered, "client_id")?.to_string()
            }
        };
        let verifier = random()?;
        let state = random()?;
        let challenge =
            URL_SAFE_NO_PAD.encode(digest::digest(&digest::SHA256, verifier.as_bytes()));
        let mut url = meta.authorization;
        url.query_pairs_mut().extend_pairs([
            ("response_type", "code"),
            ("client_id", &client_id),
            ("redirect_uri", redirect.as_str()),
            ("state", &state),
            ("code_challenge", &challenge),
            ("code_challenge_method", "S256"),
            ("resource", &meta.resource),
        ]);
        if let Some(s) = scope.or(meta.scope.as_deref()).filter(|s| !s.is_empty()) {
            url.query_pairs_mut().append_pair("scope", s);
        }
        Ok(Self {
            authorization_url: url,
            issuer: meta.issuer,
            redirect,
            verifier,
            state,
            http,
            grant: Grant {
                client_id,
                resource: meta.resource,
                token_endpoint: meta.token,
                access_token: String::new(),
                refresh_token: None,
                expires_at: None,
                login: random()?,
            },
        })
    }

    pub fn finish(mut self, callback: &str) -> Result<Grant> {
        let mut url = http_url(callback.trim())?;
        let mut code = None;
        let mut state = None;
        for (k, v) in url.query_pairs() {
            match k.as_ref() {
                "code" if code.is_none() => code = Some(v.into_owned()),
                "state" if state.is_none() => state = Some(v.into_owned()),
                "iss" if v != self.issuer => return Err("OAuth callback issuer mismatch".into()),
                "error" => return Err("OAuth consent declined or failed".into()),
                "code" | "state" => return Err("duplicate OAuth callback field".into()),
                _ => {}
            }
        }
        url.set_query(None);
        if url != self.redirect || state.as_ref() != Some(&self.state) {
            return Err("OAuth redirect or state mismatch".into());
        }
        let code = code.filter(|s| !s.is_empty()).ok_or("missing OAuth code")?;
        self.grant.exchange(
            &self.http,
            &[
                ("grant_type", "authorization_code"),
                ("code", &code),
                ("redirect_uri", self.redirect.as_str()),
                ("code_verifier", &self.verifier),
            ],
        )?;
        Ok(self.grant)
    }
}

fn matches_resource(resource: &Url, endpoint: &Url) -> bool {
    resource.origin() == endpoint.origin()
        && endpoint
            .path()
            .strip_prefix(resource.path().trim_end_matches('/'))
            .is_some_and(|tail| tail.is_empty() || tail.starts_with('/'))
}

impl Grant {
    pub(super) fn validate(&self, endpoint: &Url) -> Result<()> {
        if !matches_resource(&secure_url(&self.resource)?, endpoint) {
            return Err("OAuth resource does not match server".into());
        }
        secure_url(&self.token_endpoint)?;
        Ok(())
    }

    pub(super) fn token(&self) -> &str {
        &self.access_token
    }

    fn exchange(&mut self, http: &ureq::Agent, fields: &[(&str, &str)]) -> Result<()> {
        let url = secure_url(&self.token_endpoint)?;
        let mut form = fields.to_vec();
        form.extend([
            ("client_id", self.client_id.as_str()),
            ("resource", self.resource.as_str()),
        ]);
        let r = http.post(url.as_str()).send_form(form).map_err(transport)?;
        if matches!(r.status().as_u16(), 400 | 401) {
            return Err(LOGIN.into());
        }
        let tokens = response(r)?;
        let token = field(&tokens, "access_token")?;
        if !valid_token(token) || !field(&tokens, "token_type")?.eq_ignore_ascii_case("bearer") {
            return Err("invalid OAuth bearer token".into());
        }
        self.access_token = token.into();
        if let Some(s) = tokens["refresh_token"].as_str().filter(|s| !s.is_empty()) {
            self.refresh_token = Some(s.into());
        }
        self.expires_at = tokens["expires_in"]
            .as_u64()
            .map(|s| now().saturating_add(s));
        Ok(())
    }

    pub(super) fn access(
        &mut self,
        store: &Store,
        name: &str,
        url: &str,
        http: &ureq::Agent,
        rejected: bool,
    ) -> Result<&str> {
        let expired = |g: &Self| g.expires_at.is_some_and(|t| t <= now() + 15);
        if rejected || (expired(self) && self.refresh_token.is_some()) {
            *self = store.edit(|cfg| {
                let server = cfg.servers.get_mut(name).ok_or(LOGIN)?;
                let Auth::OAuth(Some(current)) = &mut server.auth else {
                    return Err(LOGIN.into());
                };
                if !server.enabled
                    || server.url != url
                    || current.client_id != self.client_id
                    || current.resource != self.resource
                {
                    return Err(LOGIN.into());
                }
                // A concurrent lsctl/llmd process may have spent our refresh token already.
                if current == self || expired(current) {
                    let token = current.refresh_token.clone().ok_or(LOGIN)?;
                    current.exchange(
                        http,
                        &[("grant_type", "refresh_token"), ("refresh_token", &token)],
                    )?;
                }
                Ok(current.clone())
            })?;
        }
        if self.expires_at.is_some_and(|t| t <= now()) || !valid_token(&self.access_token) {
            return Err(LOGIN.into());
        }
        Ok(&self.access_token)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reject_misdirected_callbacks_before_exchanging_codes() {
        let login = || Login {
            authorization_url: secure_url("https://example.org/auth").unwrap(),
            issuer: "https://example.org".into(),
            redirect: secure_url(REDIRECT).unwrap(),
            verifier: "pkce".into(),
            state: "valid".into(),
            grant: Grant {
                access_token: String::new(),
                expires_at: None,
                refresh_token: None,
                login: String::new(),
                resource: "https://example.org/mcp".into(),
                client_id: "client".into(),
                token_endpoint: String::new(),
            },
            http: agent(std::time::Duration::from_secs(1)),
        };
        for url in [
            format!("{REDIRECT}?code=a&state=wrong"),
            format!("{REDIRECT}?code=a&state=valid&state=valid"),
            format!("{REDIRECT}?error=access_denied&state=valid"),
            format!("{REDIRECT}?code=a&state=valid&iss=https://wrong.example.org"),
            format!("{REDIRECT}/other?code=a&state=valid"),
        ] {
            let error = login().finish(&url).err().unwrap();
            assert!(
                error.contains("callback") || error.contains("state") || error.contains("consent")
            );
        }
    }
}
