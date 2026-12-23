//! `lsctl` — talk to librestation daemons from a shell.
//!
//! ```text
//! lsctl <service> <method> [json-params]     one request, prints the result
//! lsctl <service> watch [topic-prefix ...]   print events (default: all)
//! lsctl voice <seconds> <out.raw> [history_ms]  record the clean voice stream (s16le mono)
//! lsctl wifi --help                         manage the station's saved Wi-Fi networks
//! lsctl usb --help                          configure USB Host at boot on Orion
//! lsctl show <art.txt> [seconds=5]           show 12×21 ASCII art (`#` on, `+` half) on the screen
//! lsctl migrate <etc-dir>                   split legacy station settings during installation
//! lsctl thinker --help                      select a paired agent or the built-in Thinker
//! lsctl mcp --help                          manage the voice assistant's MCP servers
//! ```
//! `<service>` is `maind`, `mediad`, `ambilightd`, `llmd`, `hassd` or a socket path.

mod mcp;
mod migrate;
mod usb;
mod wifi;

use ls_ipc::{socket_path, Client};
use serde_json::Value;
use std::io::{BufRead, BufReader, Read, Write};
use std::path::PathBuf;
use std::process::ExitCode;
use std::time::{Duration, Instant};

fn sock(s: &str) -> PathBuf {
    if s.contains('/') {
        PathBuf::from(s)
    } else {
        socket_path(s)
    }
}

fn run() -> Result<(), String> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if let [cmd, dir] = args.as_slice() {
        if cmd == "migrate" {
            return migrate::run(std::path::Path::new(dir)).map_err(|e| format!("migrate: {e}"));
        }
    }
    if args.first().is_some_and(|s| s == "thinker") {
        // Keep the pairing prompt and token rotation in one implementation.
        // Resolve the installed sibling explicitly, never a binary from PATH.
        use std::os::unix::process::CommandExt;
        let llmd = std::env::current_exe()
            .map_err(|e| e.to_string())?
            .with_file_name("llmd");
        let err = std::process::Command::new(&llmd).args(args).exec();
        return Err(format!("{}: {err}", llmd.display()));
    }
    if args.first().is_some_and(|s| s == "mcp") {
        return mcp::run(&args[1..]).map_err(|e| format!("mcp: {e}"));
    }
    if args.first().is_some_and(|s| s == "wifi") {
        return wifi::run(&args[1..]).map_err(|e| format!("wifi: {e}"));
    }
    if args.first().is_some_and(|s| s == "usb") {
        return usb::run(&args[1..]).map_err(|e| format!("usb: {e}"));
    }
    let (Some(service), Some(cmd)) = (args.first(), args.get(1)) else {
        return Err("usage: lsctl <service> <method> [json] | lsctl <service> watch [topics] | lsctl voice <seconds> <out.raw> [history_ms] | lsctl show <art.txt> [seconds] | lsctl wifi --help | lsctl usb --help | lsctl mcp --help | lsctl thinker --help".into());
    };
    if service == "voice" {
        let secs: f64 = cmd.parse().map_err(|_| "seconds")?;
        let out = args.get(2).ok_or("output file required")?;
        let hist: u64 = args.get(3).and_then(|h| h.parse().ok()).unwrap_or(0);
        let mut s =
            std::os::unix::net::UnixStream::connect(sock("voice")).map_err(|e| e.to_string())?;
        s.write_all(format!("{{\"history_ms\": {hist}}}\n").as_bytes())
            .map_err(|e| e.to_string())?;
        let mut r = BufReader::new(s);
        let mut hdr = String::new();
        r.read_line(&mut hdr).map_err(|e| e.to_string())?;
        eprintln!("{}", hdr.trim());
        let rate = serde_json::from_str::<Value>(&hdr)
            .ok()
            .and_then(|v| v["rate"].as_u64())
            .unwrap_or(16000);
        let want = (secs * rate as f64) as usize * 2;
        let mut buf = vec![0u8; want];
        r.read_exact(&mut buf).map_err(|e| e.to_string())?;
        std::fs::write(out, &buf).map_err(|e| e.to_string())?;
        return Ok(());
    }
    if service == "show" {
        let text = std::fs::read_to_string(cmd).map_err(|e| format!("{cmd}: {e}"))?;
        let art: Vec<&str> = text.lines().filter(|l| !l.trim().is_empty()).collect();
        let secs: f64 = args
            .get(2)
            .map(|s| s.parse().map_err(|_| "seconds"))
            .transpose()?
            .unwrap_or(5.0);
        // The lease belongs to this connection, so keep it open for the whole time.
        let c = Client::connect(sock("maind"), |_| {}, || {}).map_err(|e| format!("maind: {e}"))?;
        let ttl = (secs * 1000.0) as u64 + 2000;
        let r = c
            .call(
                "display.acquire",
                serde_json::json!({ "app": "lsctl", "priority": 10, "ttl_ms": ttl }),
                Duration::from_secs(5),
            )
            .map_err(|e| e.to_string())?;
        let lease = r["lease"].as_u64().ok_or("no lease")?;
        // maind caps leases (60 s by default): renew at half the granted TTL until done.
        let granted = Duration::from_millis(r["ttl_ms"].as_u64().unwrap_or(ttl));
        c.call(
            "display.show",
            serde_json::json!({ "lease": lease, "art": art }),
            Duration::from_secs(5),
        )
        .map_err(|e| e.to_string())?;
        let end = Instant::now() + Duration::from_secs_f64(secs);
        loop {
            let left = end.saturating_duration_since(Instant::now());
            if left.is_zero() {
                break;
            }
            std::thread::sleep(left.min(granted / 2));
            if Instant::now() < end {
                c.call(
                    "display.renew",
                    serde_json::json!({ "lease": lease, "ttl_ms": ttl }),
                    Duration::from_secs(5),
                )
                .map_err(|e| e.to_string())?;
            }
        }
        c.call(
            "display.release",
            serde_json::json!({ "lease": lease }),
            Duration::from_secs(5),
        )
        .map_err(|e| e.to_string())?;
        return Ok(());
    }
    let path = sock(service);
    if cmd == "watch" {
        let c = Client::connect(
            &path,
            |e| println!("{} {}", e.event, e.data),
            || std::process::exit(0),
        )
        .map_err(|e| format!("{}: {e}", path.display()))?;
        let topics: Vec<&str> = if args.len() > 2 {
            args[2..].iter().map(String::as_str).collect()
        } else {
            vec!["*"]
        };
        c.subscribe(&topics).map_err(|e| e.to_string())?;
        loop {
            std::thread::sleep(Duration::from_secs(3600));
        }
    }
    let params: Value = match args.get(2) {
        Some(p) => serde_json::from_str(p).map_err(|e| format!("params: {e}"))?,
        None => Value::Null,
    };
    let c =
        Client::connect(&path, |_| {}, || {}).map_err(|e| format!("{}: {e}", path.display()))?;
    let t = Instant::now();
    let timeout = call_timeout(cmd);
    let r = c.call(cmd, params, timeout).map_err(|e| match &e.data {
        Some(d) => format!("{e} {d}"),
        None => e.to_string(),
    })?;
    match &r {
        Value::Object(m) if m.get("ascii").and_then(Value::as_str).is_some() => {
            let mut m = m.clone();
            let art = m.remove("ascii").unwrap();
            println!("{}", serde_json::to_string_pretty(&m).unwrap());
            print!("{}", art.as_str().unwrap());
        }
        _ => println!("{}", serde_json::to_string_pretty(&r).unwrap()),
    }
    if std::env::var_os("LSCTL_TIME").is_some() {
        eprintln!("{:?}", t.elapsed());
    }
    Ok(())
}

fn main() -> ExitCode {
    match run() {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("lsctl: {e}");
            ExitCode::FAILURE
        }
    }
}

/// How long a call may take. music.* and provider transport (media.command: seek/shuffle/repeat
/// on a provider's queue) wait for the provider, up to mediad's deadline (20 s, 35 s with
/// wait: playing; music.call to llmd the same): beyond it.
fn call_timeout(method: &str) -> Duration {
    if matches!(method, "hass.list" | "hass.control") {
        return Duration::from_secs(12);
    }
    let provider = method.starts_with("music.") || method == "media.command";
    Duration::from_secs(if provider { 40 } else { 5 })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn provider_calls_outlast_mediads_deadline() {
        assert!(call_timeout("media.command") > Duration::from_secs(35));
        assert!(call_timeout("music.play") > Duration::from_secs(35));
        assert!(call_timeout("music.call") > Duration::from_secs(35));
        assert_eq!(call_timeout("volume.get"), Duration::from_secs(5));
    }
}
