//! ChatGPT (Codex) sign-in for GPT-Live and the thinking model.
//!
//! The sign-in lives in a Codex-CLI-format `auth.json` that must belong to llmd alone:
//! refresh tokens rotate, so a second holder of the same sign-in (e.g. the Codex CLI on the
//! same account file) is signed out by our refresh and vice versa. `llmd login` creates one
//! with the device-code flow (open a URL anywhere, type a code).

use base64::Engine;
use serde_json::{json, Map, Value};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

const ISSUER: &str = "https://auth.openai.com";
/// The Codex CLI's public OAuth client (used when the token does not name its own).
const CLIENT_ID: &str = "app_EMoamEEZ73f0CkXaXp7hrann";
/// Access tokens live ten days; renew a day early so a refresh never races a call.
const REFRESH_BEFORE: u64 = 24 * 3600;

#[derive(Debug, Clone)]
pub struct Creds {
    pub token: String,
    pub account: String,
    pub plan: String,
}

#[derive(Default, serde::Deserialize)]
struct Claims {
    #[serde(default)]
    exp: u64,
    #[serde(default)]
    client_id: String,
    #[serde(default, rename = "https://api.openai.com/auth")]
    auth: AuthClaims,
}

#[derive(Default, serde::Deserialize)]
struct AuthClaims {
    #[serde(default)]
    chatgpt_account_id: String,
    #[serde(default)]
    chatgpt_plan_type: String,
}

fn claims(token: &str) -> Claims {
    let mut parts = token.split('.');
    let payload = parts.nth(1).unwrap_or("");
    base64::engine::general_purpose::URL_SAFE_NO_PAD
        .decode(payload.trim_end_matches('='))
        .ok()
        .and_then(|b| serde_json::from_slice(&b).ok())
        .unwrap_or_default()
}

fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

pub fn default_path() -> PathBuf {
    if let Ok(h) = std::env::var("LLMD_AUTH") {
        return h.into();
    }
    if Path::new("/data/librestation").is_dir() {
        return "/data/librestation/var/codex-auth.json".into();
    }
    let home = std::env::var("HOME").unwrap_or_else(|_| ".".into());
    PathBuf::from(home).join(".config/librestation/codex-auth.json")
}

pub struct TokenSource {
    path: PathBuf,
    agent: ureq::Agent,
    lock: Mutex<()>,
    /// Off when the file is shared with the Codex CLI (`~/.codex/auth.json`): then Codex keeps
    /// it fresh, and refreshing here would sign Codex out.
    refresh: bool,
}

pub const SIGN_IN: &str = "ChatGPT sign-in is missing or expired: run `llmd login`";

impl TokenSource {
    pub fn new(path: PathBuf, agent: ureq::Agent, refresh: bool) -> Self {
        TokenSource {
            path,
            agent,
            lock: Mutex::new(()),
            refresh,
        }
    }

    /// A valid access token, refreshed first when it is about to expire (or `force`, after a 401).
    pub fn creds(&self, force: bool) -> Result<Creds, String> {
        let _g = self.lock.lock().unwrap();
        let mut file = self.read()?;
        let tokens = file
            .get("tokens")
            .and_then(Value::as_object)
            .cloned()
            .ok_or(SIGN_IN)?;
        let mut access = tokens
            .get("access_token")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        if access.is_empty() {
            return Err(SIGN_IN.into());
        }
        let mut c = claims(&access);
        if !self.refresh {
            if c.exp != 0 && now() + 60 > c.exp {
                return Err(format!(
                    "the access token in {} has expired; run any `codex` command to refresh it",
                    self.path.display()
                ));
            }
        } else if force || c.exp == 0 || now() + REFRESH_BEFORE > c.exp {
            match self.refresh(&mut file, &tokens, &c) {
                Ok(fresh) => {
                    access = fresh;
                    c = claims(&access);
                }
                // An early refresh may fail while the token still works.
                Err(e) if !force && c.exp > now() + 60 => log::warn!("token refresh: {e}"),
                Err(e) => return Err(e),
            }
        }
        let account = tokens
            .get("account_id")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .unwrap_or(c.auth.chatgpt_account_id);
        if account.is_empty() {
            return Err(SIGN_IN.into());
        }
        Ok(Creds {
            token: access,
            account,
            plan: c.auth.chatgpt_plan_type,
        })
    }

    fn read(&self) -> Result<Map<String, Value>, String> {
        let text = match std::fs::read_to_string(&self.path) {
            Ok(t) => t,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                return Err(format!("{SIGN_IN} (no {})", self.path.display()))
            }
            Err(e) => return Err(format!("{}: {e}", self.path.display())),
        };
        serde_json::from_str(&text).map_err(|e| format!("{}: {e}", self.path.display()))
    }

    fn refresh(
        &self,
        file: &mut Map<String, Value>,
        tokens: &Map<String, Value>,
        c: &Claims,
    ) -> Result<String, String> {
        let refresh = tokens
            .get("refresh_token")
            .and_then(Value::as_str)
            .ok_or(SIGN_IN)?;
        let client = if c.client_id.is_empty() {
            CLIENT_ID
        } else {
            &c.client_id
        };
        // The exchange spends the refresh token: do not start it if the result cannot be saved.
        self.write(file)?;
        let mut r = self
            .agent
            .post(&format!("{ISSUER}/oauth/token"))
            .header("Accept", "application/json")
            .send_form([
                ("client_id", client),
                ("grant_type", "refresh_token"),
                ("refresh_token", refresh),
                ("scope", "openid profile email"),
            ])
            .map_err(|e| format!("token refresh: {e}"))?;
        let status = r.status().as_u16();
        if status == 400 || status == 401 {
            return Err(SIGN_IN.into());
        }
        if status / 100 != 2 {
            return Err(format!("token refresh: HTTP {status}"));
        }
        let v: Value = r
            .body_mut()
            .read_json()
            .map_err(|e| format!("token refresh: {e}"))?;
        let access = v["access_token"]
            .as_str()
            .filter(|s| !s.is_empty())
            .ok_or("token refresh: unexpected response")?
            .to_string();
        let mut t = tokens.clone();
        t.insert("access_token".into(), json!(access));
        for k in ["refresh_token", "id_token"] {
            if let Some(s) = v[k].as_str().filter(|s| !s.is_empty()) {
                t.insert(k.into(), json!(s));
            }
        }
        file.insert("tokens".into(), Value::Object(t));
        file.insert("last_refresh".into(), json!(now()));
        // The old refresh token is spent: losing the new one would sign us out.
        self.write(file)?;
        log::info!("ChatGPT sign-in refreshed");
        Ok(access)
    }

    fn write(&self, file: &Map<String, Value>) -> Result<(), String> {
        write_private(&self.path, &serde_json::to_vec_pretty(file).unwrap())
    }
}

/// Keep credentials private even during concurrent login and token rotation.
pub(crate) fn write_private(path: &Path, bytes: &[u8]) -> Result<(), String> {
    use std::io::Write;
    let dir = path
        .parent()
        .filter(|d| !d.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    let save = || -> std::io::Result<()> {
        std::fs::create_dir_all(dir)?;
        // A fresh 0600 sibling, removed on every failure before the rename.
        let mut tmp = tempfile::NamedTempFile::new_in(dir)?;
        tmp.write_all(bytes)?;
        tmp.as_file().sync_all()?;
        tmp.persist(path)?;
        std::fs::File::open(dir)?.sync_all()
    };
    save().map_err(|e| format!("{}: {e}", path.display()))
}

/// Device-code sign-in (`llmd login`): prints a URL and a code, waits up to 15 minutes.
pub fn device_login(agent: &ureq::Agent, path: &Path) -> Result<(), String> {
    let post = |url: &str, body: Value| -> Result<(u16, Value), String> {
        let mut r = agent
            .post(url)
            .send_json(&body)
            .map_err(|e| e.to_string())?;
        let s = r.status().as_u16();
        let v = if s / 100 == 2 {
            r.body_mut().read_json().unwrap_or(Value::Null)
        } else {
            Value::Null
        };
        Ok((s, v))
    };
    let (s, v) = post(
        &format!("{ISSUER}/api/accounts/deviceauth/usercode"),
        json!({ "client_id": CLIENT_ID }),
    )?;
    if s / 100 != 2 {
        return Err(format!("sign-in code request failed (HTTP {s})"));
    }
    let id = v["device_auth_id"]
        .as_str()
        .ok_or("no device_auth_id")?
        .to_string();
    let code = v["user_code"]
        .as_str()
        .or(v["usercode"].as_str())
        .ok_or("no user code")?
        .to_string();
    let interval = v["interval"]
        .as_u64()
        .or_else(|| v["interval"].as_str().and_then(|s| s.trim().parse().ok()))
        .unwrap_or(5)
        .max(1);
    println!("Open {ISSUER}/codex/device in any browser and enter the code: {code}");
    let deadline = now() + 15 * 60;
    let granted = loop {
        let (s, v) = post(
            &format!("{ISSUER}/api/accounts/deviceauth/token"),
            json!({ "device_auth_id": id, "user_code": code }),
        )?;
        if s / 100 == 2 {
            break v;
        }
        if s != 403 && s != 404 {
            return Err(format!("sign-in failed (HTTP {s})"));
        }
        if now() > deadline {
            return Err("the sign-in code expired before it was used".into());
        }
        std::thread::sleep(Duration::from_secs(interval));
    };
    let auth_code = granted["authorization_code"]
        .as_str()
        .ok_or("no authorization code")?;
    let verifier = granted["code_verifier"].as_str().unwrap_or("");
    let redirect = format!("{ISSUER}/deviceauth/callback");
    let mut r = agent
        .post(&format!("{ISSUER}/oauth/token"))
        .send_form([
            ("grant_type", "authorization_code"),
            ("code", auth_code),
            ("redirect_uri", redirect.as_str()),
            ("client_id", CLIENT_ID),
            ("code_verifier", verifier),
        ])
        .map_err(|e| e.to_string())?;
    if r.status().as_u16() / 100 != 2 {
        return Err(format!("token exchange failed (HTTP {})", r.status()));
    }
    let t: Value = r.body_mut().read_json().map_err(|e| e.to_string())?;
    let access = t["access_token"].as_str().unwrap_or("");
    let refresh = t["refresh_token"].as_str().unwrap_or("");
    if access.is_empty() || refresh.is_empty() {
        return Err("token exchange returned no tokens".into());
    }
    let id_token = t["id_token"].as_str().unwrap_or("");
    let account = Some(claims(access).auth.chatgpt_account_id)
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| claims(id_token).auth.chatgpt_account_id);
    let file = json!({
        "auth_mode": "chatgpt",
        "OPENAI_API_KEY": null,
        "tokens": { "id_token": id_token, "access_token": access, "refresh_token": refresh, "account_id": account },
        "last_refresh": now(),
    });
    write_private(path, &serde_json::to_vec_pretty(&file).unwrap())?;
    println!(
        "Signed in (plan: {}). Saved to {}",
        claims(access).auth.chatgpt_plan_type,
        path.display()
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn private_writes_never_reuse_a_predictable_sibling() {
        use std::os::unix::fs::{symlink, PermissionsExt};
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("auth.json");
        let other = dir.path().join("other");
        std::fs::write(&other, "unchanged").unwrap();
        symlink(&other, path.with_extension("tmp")).unwrap();
        write_private(&path, b"old").unwrap();
        write_private(&path, b"rotated").unwrap();
        assert_eq!(std::fs::read(&other).unwrap(), b"unchanged");
        assert_eq!(std::fs::read(&path).unwrap(), b"rotated");
        assert_eq!(
            std::fs::metadata(path).unwrap().permissions().mode() & 0o777,
            0o600
        );
    }

    #[test]
    fn the_refresh_token_is_not_spent_when_the_file_cannot_be_saved() {
        let dir = tempfile::tempdir().unwrap();
        // No file can replace a directory. The proxy is closed, so nothing is sent.
        let agent = crate::net::agent(Some("http://127.0.0.1:1"), Duration::from_secs(1)).unwrap();
        let source = TokenSource::new(dir.path().into(), agent, true);
        let tokens = Map::from_iter([("refresh_token".into(), json!("old"))]);
        let error = source
            .refresh(&mut Map::new(), &tokens, &Claims::default())
            .unwrap_err();
        assert!(!error.starts_with("token refresh"), "{error}");
    }

    #[test]
    fn reads_jwt_claims() {
        let payload = base64::engine::general_purpose::URL_SAFE_NO_PAD
            .encode(r#"{"exp":123,"https://api.openai.com/auth":{"chatgpt_account_id":"acc","chatgpt_plan_type":"plus"}}"#);
        let c = claims(&format!("h.{payload}.s"));
        assert_eq!(
            (
                c.exp,
                c.auth.chatgpt_account_id.as_str(),
                c.auth.chatgpt_plan_type.as_str()
            ),
            (123, "acc", "plus")
        );
        assert_eq!(claims("garbage").exp, 0);
    }
}
