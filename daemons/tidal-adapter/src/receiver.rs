//! The TIDAL Connect receiver: a package of its own next to the station's daemons, with its own
//! shell configuration (it may hold a proxy's password, so only the name is read from it).
//!
//! The package always starts its receiver at boot. Switched off here, a marker file remembers it
//! and `keep_off` stops the receiver again after a boot.
use ls_ipc::{RpcError, RpcResult};
use serde::Deserialize;
use serde_json::json;
use std::fs;
use std::io::{self, Write};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::Path;
use std::process::{Command, Stdio};
use std::time::Duration;

const DIR: &str = "/data/local/opt/tidal-connect";
const PID: &str = "/run/tidal-connect/tcng.pid";
const OFF: &str = "/data/librestation/var/tidal-off";
const DEFAULT_NAME: &str = "Yandex Station 3"; // of tidal.sh

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Change {
    enabled: Option<bool>,
    name: Option<String>,
}

/// The value of a line `FRIENDLY_NAME='Kitchen'`.
fn name_in(conf: &str) -> Option<String> {
    let v = conf
        .lines()
        .rev()
        .find_map(|l| l.trim().strip_prefix("FRIENDLY_NAME="))?
        .trim();
    let quoted = |q: char| v.strip_prefix(q).and_then(|v| v.strip_suffix(q));
    let v = quoted('\'').or(quoted('"')).unwrap_or(v);
    (!v.is_empty()).then(|| v.replace(r"'\''", "'"))
}

fn with_name(conf: &str, name: &str) -> String {
    let line = format!("FRIENDLY_NAME='{}'", name.replace('\'', r"'\''"));
    let mut lines: Vec<&str> = conf
        .lines()
        .filter(|l| !l.trim().starts_with("FRIENDLY_NAME="))
        .collect();
    lines.push(&line);
    lines.join("\n") + "\n"
}

fn supervised() -> bool {
    fs::read_to_string(PID).is_ok_and(|pid| Path::new("/proc").join(pid.trim()).is_dir())
}

fn failed(e: impl std::fmt::Display) -> RpcError {
    RpcError::new(RpcError::INTERNAL, format!("TIDAL Connect: {e}"))
}

fn sh(script: &str, args: &[&str]) -> Result<(), RpcError> {
    let done = Command::new("sh")
        .arg(script)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .map_err(failed)?;
    done.success()
        .then_some(())
        .ok_or_else(|| failed(format!("{script}: {done}")))
}

fn stop() -> Result<(), RpcError> {
    sh("/data/librestation/init/supervise.sh", &["--stop", PID])
}

/// `{"installed": false}` on a station without the package.
fn get() -> RpcResult {
    let Ok(conf) = fs::read_to_string(format!("{DIR}/etc/tidal.conf")) else {
        return Ok(json!({ "installed": false }));
    };
    let has = |file: &str| fs::metadata(format!("{DIR}/etc/{file}")).is_ok_and(|m| m.len() > 0);
    Ok(json!({
        "installed": true,
        "enabled": !Path::new(OFF).exists(),
        "running": running(&format!("{DIR}/bin/tidal-connect-ng")),
        "name": name_in(&conf).unwrap_or_else(|| DEFAULT_NAME.into()),
        "signed_in": has("tidal-session.json"),
    }))
}

fn set(change: Change) -> RpcResult {
    let file = format!("{DIR}/etc/tidal.conf");
    let conf = fs::read_to_string(&file)
        .map_err(|_| RpcError::refused("TIDAL Connect is not installed"))?;
    if let Some(name) = &change.name {
        let name = name.trim();
        if !(1..=60).contains(&name.len()) || name.chars().any(char::is_control) {
            return Err(RpcError::bad_params("a name takes 1–60 bytes of text"));
        }
        if name_in(&conf).as_deref() != Some(name) {
            replace(Path::new(&file), with_name(&conf, name).as_bytes()).map_err(failed)?;
            // Its supervisor starts it again with the new name.
            terminate(&format!("{DIR}/bin/tidal-connect-ng"));
        }
    }
    match change.enabled {
        Some(true) => {
            if let Err(e) = fs::remove_file(OFF) {
                if e.kind() != std::io::ErrorKind::NotFound {
                    return Err(failed(e));
                }
            }
            if !supervised() {
                sh(&format!("{DIR}/tidal.sh"), &["start"])?;
            }
        }
        Some(false) => {
            fs::write(OFF, "").map_err(failed)?;
            stop()?;
        }
        None => {}
    }
    get()
}

/// The package starts after this adapter, within the first minutes.
fn keep_off() {
    for _ in 0..60 {
        if !Path::new(OFF).exists() {
            return;
        }
        if supervised() {
            log::info!("TIDAL Connect is switched off, stopping it");
            let _ = stop();
        }
        std::thread::sleep(Duration::from_secs(5));
    }
}

/// `write_atomic` with the owner and mode of the file it replaces: some of them are private.
fn replace(path: &Path, data: &[u8]) -> io::Result<()> {
    let old = fs::metadata(path)?;
    let mut tmp = path.as_os_str().to_owned();
    tmp.push(".adapter");
    let _ = fs::remove_file(&tmp); // left by a power loss
    let write = || {
        let mut f = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&tmp)?;
        f.write_all(data)?;
        std::os::unix::fs::fchown(&f, Some(old.uid()), Some(old.gid()))?;
        f.set_permissions(fs::Permissions::from_mode(old.mode() & 0o777))?;
        f.sync_all()?;
        fs::rename(&tmp, path)
    };
    write().inspect_err(|_| {
        let _ = fs::remove_file(&tmp);
    })?;
    match path.parent() {
        Some(dir) => fs::File::open(dir)?.sync_all(),
        None => Ok(()),
    }
}

/// Processes of this executable. Not by name: threads and shell scripts have names too.
fn pids(exe: &str) -> Vec<i32> {
    let Ok(procs) = fs::read_dir("/proc") else {
        return Vec::new(); // a development machine
    };
    let of = |p: fs::DirEntry| {
        let pid = p.file_name().to_str()?.parse().ok()?;
        let link = fs::read_link(p.path().join("exe")).ok()?;
        let link = link.to_str()?;
        // An update replaces the file under a running daemon.
        (link.strip_suffix(" (deleted)").unwrap_or(link) == exe).then_some(pid)
    };
    procs.flatten().filter_map(of).collect()
}

fn running(exe: &str) -> bool {
    !pids(exe).is_empty()
}

/// Asks a supervised program to exit; `supervise.sh` starts it again a second later. False when
/// it does not run.
fn terminate(exe: &str) -> bool {
    pids(exe)
        .into_iter()
        // SAFETY: plain signal to a process just identified.
        .fold(false, |any, pid| {
            any | (unsafe { libc::kill(pid, libc::SIGTERM) } == 0)
        })
}

/// Keep package operations off the playback control loop.
pub fn serve() -> std::io::Result<()> {
    use ls_ipc::{socket_path, Server, ServerMsg};
    let (tx, rx) = std::sync::mpsc::channel();
    let api = Server::bind(socket_path(ls_ipc::services::TIDAL), tx, |m| m)?;
    std::thread::spawn(keep_off);
    std::thread::spawn(move || {
        for msg in rx {
            if let ServerMsg::Request { client, req } = msg {
                let result = match req.method.as_str() {
                    "tidal.status" => get(),
                    "tidal.set" => ls_ipc::params(&req.params).and_then(set),
                    _ => Err(RpcError::no_method(&req.method)),
                };
                api.reply(client, req.id, result);
            }
        }
    });
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn changes_only_the_name() {
        let conf = "# c\nFRIENDLY_NAME='Old'\nSOCKS5_PROXY='socks5://u:p@h'\n";
        assert_eq!(name_in(conf).unwrap(), "Old");
        let new = with_name(conf, "Кухня's $(reboot)");
        assert_eq!(name_in(&new).unwrap(), "Кухня's $(reboot)");
        assert!(new.contains("SOCKS5_PROXY='socks5://u:p@h'\n"));
        // A shell reads back the same, and runs nothing.
        let out = Command::new("sh")
            .args(["-c", &format!("{new}printf %s \"$FRIENDLY_NAME\"")])
            .output()
            .unwrap();
        assert_eq!(String::from_utf8(out.stdout).unwrap(), "Кухня's $(reboot)");
        assert_eq!(name_in("FRIENDLY_NAME=\n"), None);
    }
}
