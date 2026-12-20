//! Station-owned USB boot policy. Independent of the IPC daemons, like `lsctl wifi`.
mod host;

use serde_json::{json, Value};
use std::fs;
use std::io;
use std::os::unix::net::UnixDatagram;
use std::path::Path;

type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;

const HELP: &str = "\
lsctl usb [status]       Show the saved setting and current USB role
lsctl usb host on|off    Save the USB Host setting for the next boot
lsctl usb apply          Start Host now if enabled (also run at boot)

Orion only. Settings live in /data/librestation/etc/usb.json.
Host replaces USB gadget mode, including wired ADB. Wi-Fi and BLE are separate.
Turning the setting off leaves attached disks online until reboot.
No disks are mounted or formatted.";

fn config(path: &Path) -> Result<Value> {
    let v: Value = match fs::read(path) {
        Ok(data) => serde_json::from_slice(&data)?,
        Err(e) if e.kind() == io::ErrorKind::NotFound => json!({"host": false}),
        Err(e) => return Err(e.into()),
    };
    if !v["host"].is_boolean() {
        return Err(format!("{} needs a boolean host field", path.display()).into());
    }
    Ok(v)
}

fn save(path: &Path, enabled: bool) -> Result<()> {
    let mut v = config(path)?;
    v["host"] = json!(enabled);
    ls_ipc::write_atomic(path, format!("{v}\n").as_bytes())?;
    Ok(())
}

#[cfg(target_os = "linux")]
fn lock() -> io::Result<UnixDatagram> {
    use std::os::linux::net::SocketAddrExt;
    use std::os::unix::net::SocketAddr;
    // Serialize config writes and live transitions. Released automatically on exit.
    UnixDatagram::bind_addr(&SocketAddr::from_abstract_name(b"lsctl-usb")?)
}

#[cfg(not(target_os = "linux"))]
fn lock() -> io::Result<UnixDatagram> {
    Err(io::Error::other("run lsctl usb on the station"))
}

pub fn run(args: &[String]) -> Result<()> {
    let path = Path::new("/data/librestation/etc/usb.json");
    let sys = Path::new("/sys");
    let args: Vec<_> = args.iter().map(String::as_str).collect();
    match args.as_slice() {
        ["--help" | "-h" | "help"] => println!("{HELP}"),
        [] | ["status"] => {
            println!("host_on_boot={}", config(path)?["host"]);
            println!("role={}", host::role(sys));
        }
        ["host", state @ ("on" | "off")] => {
            let _guard = lock()?;
            save(path, *state == "on")?;
            println!(
                "USB Host at next boot: {state}. Current role: {}.",
                host::role(sys)
            );
        }
        ["apply"] => {
            let _guard = lock()?;
            if config(path)?["host"] == true {
                host::enable(sys)?;
                println!("USB Host active");
            } else {
                println!("USB Host disabled at boot. Current role unchanged.");
            }
        }
        _ => return Err(HELP.into()),
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn opt_in_survives_reload_and_preserves_other_fields() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("usb.json");
        assert_eq!(config(&path).unwrap()["host"], false);
        assert!(!path.exists());
        save(&path, true).unwrap();
        assert_eq!(config(&path).unwrap()["host"], true);
        fs::write(&path, br#"{"host":true,"other":3}"#).unwrap();
        save(&path, false).unwrap();
        assert_eq!(config(&path).unwrap(), json!({"host":false, "other":3}));
    }

    #[test]
    fn invalid_config_is_never_applied_or_overwritten() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("usb.json");
        for raw in ["{", "{}", r#"{"host":"off"}"#, r#"{"host":1}"#] {
            fs::write(&path, raw).unwrap();
            assert!(config(&path).is_err());
            assert!(save(&path, true).is_err());
            assert_eq!(fs::read_to_string(&path).unwrap(), raw);
        }
        assert!(run(&["host".into(), "enable".into()]).is_err());
    }
}
