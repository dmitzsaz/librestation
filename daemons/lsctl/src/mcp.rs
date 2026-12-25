//! Manage the station's private MCP config even when the assistant is offline.
use ls_ipc::{services, socket_path, Client};
use ls_mcp::{oauth, Auth, Result, Server, Session, Store, Wake};
use serde_json::{json, Value};
use std::io::{self, IsTerminal, Write};
use std::time::Duration;

const HELP: &str = "\
lsctl mcp [list]                    Saved servers (no credentials or URL paths)
lsctl mcp status                    Live descriptions, tools and errors from llmd
lsctl mcp add NAME URL [options]    Register a Streamable HTTP(S) endpoint
lsctl mcp set NAME [options]        Change settings without changing the URL
lsctl mcp enable|disable NAME       Connect or pause without removing settings
lsctl mcp remove NAME               Delete a saved server and its credentials
lsctl mcp login NAME [--client-id ID] [--scope 'a b'] [--redirect-uri URI]
lsctl mcp logout NAME               Forget local OAuth tokens and block access
lsctl mcp tools NAME                Discover allowed tools and schemas directly
lsctl mcp call NAME TOOL [JSON]     Execute an allowed tool with JSON arguments
lsctl mcp reload                    Reload the file after manual edits

Options for add/set:
  --description TEXT                Override the MCP description ('' resets)
  --allow TOOL,TOOL                 Allow only these names (default '*' = all)
  --read-only TOOL,TOOL             Safe to retry once on temporary failure ('' resets)
  --timeout-ms N                    Request deadline (default 15000)
  --wake own|all|project:ID|thread:ID|off
                                    Announce T3 Code completions (default off)
  --token | --token-stdin           Bearer token via hidden prompt or pipe
  --oauth                           Require login before connecting
  --anonymous                       Clear credentials

OAuth uses authorization code + PKCE. Use a public client with redirect
http://127.0.0.1:8765/callback or omit --client-id for dynamic registration.
Use SSH with a terminal (-t) for private prompts. Changes notify llmd.
Config: /data/librestation/etc/mcp.json (override with LS_MCP_CONFIG).";

fn ipc(method: &str) -> Result<Value> {
    let c = Client::connect(socket_path(services::LLMD), |_| {}, || {})
        .map_err(|e| format!("llmd: {e}"))?;
    c.call(method, Value::Null, Duration::from_secs(3))
        .map_err(|e| e.message)
}

fn private_line(prompt: &str, pipe: bool) -> Result<String> {
    match (io::stdin().is_terminal(), pipe) {
        (true, false) => rpassword::prompt_password(prompt).map_err(|e| e.to_string()),
        (false, true) => {
            let mut line = String::new();
            io::stdin()
                .read_line(&mut line)
                .map_err(|e| e.to_string())?;
            Ok(line.trim_end_matches(['\r', '\n']).to_owned())
        }
        _ => Err("use a terminal for hidden input or pipe --token-stdin".into()),
    }
}

fn settings(server: &mut Server, mut args: &[&str]) -> Result<()> {
    let mut auth = None;
    while let Some((&flag, rest)) = args.split_first() {
        args = rest;
        match flag {
            "--oauth" | "--anonymous" | "--token" | "--token-stdin" => {
                if auth.replace(flag).is_some() {
                    return Err("choose one authentication method".into());
                }
            }
            "--description" | "--allow" | "--read-only" | "--timeout-ms" | "--wake" => {
                let (&value, rest) = args.split_first().ok_or(HELP)?;
                args = rest;
                match flag {
                    "--description" => server.description = value.into(),
                    "--wake" => {
                        server.wake = match value {
                            "off" => Wake::Off,
                            "own" => Wake::Own,
                            "all" => Wake::All,
                            _ => match value.split_once(':') {
                                Some(("project", id)) if !id.is_empty() => Wake::Project(id.into()),
                                Some(("thread", id)) if !id.is_empty() => Wake::Thread(id.into()),
                                _ => return Err(HELP.into()),
                            },
                        }
                    }
                    "--allow" if value == "*" => server.allowed_tools = None,
                    "--read-only" if value.is_empty() => server.read_only_tools.clear(),
                    "--allow" | "--read-only" => {
                        let names: Vec<_> = value.split(',').map(str::trim).collect();
                        if names
                            .iter()
                            .any(|t| t.is_empty() || t.chars().any(char::is_control))
                        {
                            return Err("use comma-separated tool names".into());
                        }
                        let tools = names.into_iter().map(str::to_string).collect();
                        if flag == "--read-only" {
                            server.read_only_tools = tools;
                        } else {
                            server.allowed_tools = Some(tools);
                        }
                    }
                    _ => server.timeout_ms = value.parse().map_err(|_| "invalid timeout")?,
                }
            }
            _ => return Err(HELP.into()),
        }
    }
    if let Some(flag) = auth {
        server.auth = match flag {
            "--anonymous" => Auth::None,
            "--oauth" => Auth::OAuth(None),
            _ => Auth::Bearer(private_line("Bearer token: ", flag == "--token-stdin")?),
        };
    }
    Ok(())
}

fn login(server: &Server, mut args: &[&str]) -> Result<Auth> {
    let (mut client, mut scope, mut redirect) = (None, None, oauth::REDIRECT);
    while let [flag, value, rest @ ..] = args {
        match *flag {
            "--client-id" => client = Some(*value),
            "--scope" => scope = Some(*value),
            "--redirect-uri" => redirect = value,
            _ => return Err(HELP.into()),
        }
        args = rest;
    }
    if !args.is_empty() {
        return Err(HELP.into());
    }
    let login = oauth::Login::start(server, client, redirect, scope)?;
    println!("Open this URL in your browser:\n{}\nAfter consent, copy the full redirect URL from the address bar, even if the loopback page fails to load.", login.authorization_url);
    io::stdout().flush().map_err(|e| e.to_string())?;
    let callback = private_line("Redirect URL: ", !io::stdin().is_terminal())?;
    Ok(Auth::OAuth(Some(login.finish(&callback)?)))
}

fn summary(name: &str, s: &Server) -> Result<Value> {
    let auth = match s.auth {
        Auth::None => "anonymous",
        Auth::Bearer(_) => "bearer",
        Auth::OAuth(None) => "login required",
        Auth::OAuth(Some(_)) => "oauth",
    };
    Ok(
        json!({"name":name,"origin":s.origin()?,"enabled":s.enabled,"auth":auth,
        "description":s.description,"allowed_tools":s.allowed_tools,"read_only_tools":s.read_only_tools,
        "timeout_ms":s.timeout_ms,"wake":s.wake}),
    )
}

fn edit(store: &Store, args: &[&str]) -> Result<()> {
    let [op, name, rest @ ..] = args else {
        return Err(HELP.into());
    };
    let name = *name;
    let config = store.read()?;
    let before = config.servers.get(name);
    let after = match (*op, rest) {
        ("add", [url, opts @ ..]) => {
            if before.is_some() {
                return Err("already saved, use set or remove first".into());
            }
            let mut s = Server {
                url: url.to_string(),
                ..Server::default()
            };
            settings(&mut s, opts)?;
            Some(s)
        }
        ("set" | "enable" | "disable" | "login" | "logout" | "remove", _) => {
            let mut s = config.get(name)?.clone();
            match (*op, rest) {
                ("set", [_, ..]) => settings(&mut s, rest)?,
                ("enable" | "disable", []) => s.enabled = *op == "enable",
                ("login", _) => s.auth = login(&s, rest)?,
                ("logout", []) if matches!(s.auth, Auth::OAuth(_)) => s.auth = Auth::OAuth(None),
                ("logout", []) => return Err("server does not use OAuth".into()),
                ("remove", []) => {}
                _ => return Err(HELP.into()),
            }
            (*op != "remove").then_some(s)
        }
        _ => return Err(HELP.into()),
    };
    // Never hold the write lock during a prompt or overwrite a concurrent token rotation.
    store.edit(|cfg| {
        if cfg.servers.get(name) != before {
            return Err("server changed during this command, try again".into());
        }
        if let Some(server) = after {
            cfg.servers.insert(name.into(), server);
        } else {
            cfg.servers.remove(name);
        }
        Ok(())
    })?;
    Ok(())
}

/// Large catalogs are often piped through head. A closed reader is normal.
fn output(text: &str) -> Result<()> {
    match writeln!(io::stdout().lock(), "{text}") {
        Err(e) if e.kind() != io::ErrorKind::BrokenPipe => Err(e.to_string()),
        _ => Ok(()),
    }
}

pub fn run(args: &[String]) -> Result<()> {
    let store = Store::default();
    let args: Vec<_> = args.iter().map(String::as_str).collect();
    let out = match args.as_slice() {
        ["--help" | "-h" | "help"] => return output(HELP),
        [] | ["list"] => Value::Array(
            store
                .read()?
                .servers
                .iter()
                .map(|(name, s)| summary(name, s))
                .collect::<Result<Vec<_>>>()?,
        ),
        ["status"] => ipc("mcp.status")?,
        ["reload"] => ipc("mcp.reload")?,
        ["tools", name] => {
            let session = Session::connect(&store, name, store.read()?.get(name)?)?;
            json!(session.tools())
        }
        ["call", name, tool, rest @ ..] if rest.len() <= 1 => {
            let args = serde_json::from_str(rest.first().copied().unwrap_or("{}"))
                .map_err(|_| "invalid JSON arguments")?;
            let mut session = Session::connect(&store, name, store.read()?.get(name)?)?;
            let result = session.call(tool, &args)?;
            return output(&result);
        }
        args => {
            edit(&store, args)?;
            if let Err(e) = ipc("mcp.reload") {
                eprintln!("Saved for next start. Could not reload llmd: {e}");
            }
            output(&format!("Saved MCP settings for {}", args[1]))?;
            if args.contains(&"--oauth") {
                output(&format!("Sign in with lsctl mcp login {}", args[1]))?;
            }
            return Ok(());
        }
    };
    output(&serde_json::to_string_pretty(&out).unwrap())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn read_only_declarations_are_exact_private_settings_and_do_not_grant_access() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store(dir.path().join("mcp.json"));
        edit(
            &store,
            &["add", "notes", "https://example.org", "--allow", "search"],
        )
        .unwrap();
        assert!(store
            .read()
            .unwrap()
            .get("notes")
            .unwrap()
            .read_only_tools
            .is_empty());
        edit(&store, &["set", "notes", "--read-only", "search, read"]).unwrap();
        let cfg = store.read().unwrap();
        let server = cfg.get("notes").unwrap();
        assert_eq!(
            server.read_only_tools,
            ["search".into(), "read".into()].into()
        );
        assert!(!server.allows("read"));
        assert_eq!(
            summary("notes", server).unwrap()["read_only_tools"],
            json!(["read", "search"])
        );
        for bad in ["*", "a,*", "read,"] {
            assert!(edit(&store, &["set", "notes", "--read-only", bad]).is_err());
        }
        edit(&store, &["set", "notes", "--read-only", ""]).unwrap();
        assert!(store
            .read()
            .unwrap()
            .get("notes")
            .unwrap()
            .read_only_tools
            .is_empty());
    }

    #[test]
    fn config_edits_are_private_and_reject_invalid_updates() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store(dir.path().join("mcp.json"));
        edit(
            &store,
            &[
                "add",
                "demo",
                "https://example.org/secret?key=private",
                "--allow",
                "a,b",
                "--wake",
                "thread:123",
                "--oauth",
            ],
        )
        .unwrap();
        let cfg = store.read().unwrap();
        let s = cfg.get("demo").unwrap();
        assert!(s.allows("a") && !s.allows("c"));
        assert!(s.wake == Wake::Thread("123".into()));
        assert!(!s.available());
        let info = summary("demo", s).unwrap().to_string();
        assert!(!info.contains("secret") && !info.contains("private"));
        assert!(edit(&store, &["add", "demo", "https://example.org"]).is_err());
        assert!(edit(&store, &["set", "demo", "--timeout-ms", "0"]).is_err());
        assert!(edit(&store, &["set", "demo", "--wake", "thread:"]).is_err());
        assert!(edit(&store, &["add", "bad", "file:///tmp"]).is_err());
        assert!(edit(&store, &["add", "bad", "http://example.org/mcp", "--oauth"]).is_err());
        assert!(store.read().unwrap().get("demo").unwrap() == s);
        edit(&store, &["set", "demo", "--anonymous", "--wake", "off"]).unwrap();
        assert!(store.read().unwrap().get("demo").unwrap().available());
        edit(&store, &["disable", "demo"]).unwrap();
        assert!(!store.read().unwrap().get("demo").unwrap().available());
        edit(&store, &["remove", "demo"]).unwrap();
        assert!(store.read().unwrap().servers.is_empty());
        std::fs::write(&store.0, "broken").unwrap();
        assert!(edit(&store, &["add", "demo", "https://example.org"]).is_err());
        assert_eq!(std::fs::read_to_string(&store.0).unwrap(), "broken");
    }
}
