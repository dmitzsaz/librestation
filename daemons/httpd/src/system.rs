//! Facts about the machine and the few things only the sibling `lsctl` knows how to do.
use ls_ipc::{RpcError, RpcResult};
use serde_json::{json, Value};
use std::fs;
use std::process::Command;

fn read(path: &str) -> Option<String> {
    Some(fs::read_to_string(path).ok()?.trim().to_owned())
}

/// Stable per station: the end of the Wi-Fi MAC address, as on the sticker.
pub fn station_id() -> String {
    read("/sys/class/net/wlan0/address")
        .map(|mac| mac.replace(':', ""))
        .filter(|mac| mac.len() == 12 && mac.bytes().all(|b| b.is_ascii_hexdigit()))
        .map_or_else(|| "sim".into(), |mac| mac[6..].to_owned())
}

/// `MemTotal: 123 kB` → bytes.
fn meminfo(text: &str, key: &str) -> Option<u64> {
    let line = text
        .lines()
        .find_map(|l| l.strip_prefix(key)?.strip_prefix(':'))?;
    Some(line.trim().strip_suffix("kB")?.trim().parse::<u64>().ok()? * 1024)
}

fn disk(path: &str) -> Option<Value> {
    let path = std::ffi::CString::new(path).ok()?;
    // SAFETY: a zeroed statvfs is valid, and the call only writes into it.
    let st = unsafe {
        let mut st: libc::statvfs = std::mem::zeroed();
        (libc::statvfs(path.as_ptr(), &mut st) == 0).then_some(st)?
    };
    let block = st.f_frsize as u64;
    Some(json!({
        "total": st.f_blocks as u64 * block,
        "free": st.f_bavail as u64 * block,
    }))
}

pub fn info() -> Value {
    let mem = read("/proc/meminfo").unwrap_or_default();
    json!({
        "version": env!("CARGO_PKG_VERSION"),
        "hostname": read("/proc/sys/kernel/hostname"),
        "kernel": read("/proc/sys/kernel/osrelease"),
        "uptime_s": read("/proc/uptime")
            .and_then(|s| s.split(['.', ' ']).next()?.parse::<u64>().ok()),
        "load": read("/proc/loadavg")
            .and_then(|s| s.split(' ').next()?.parse::<f32>().ok()),
        "temperature_c": read("/sys/class/thermal/thermal_zone0/temp")
            .and_then(|s| Some(s.parse::<f32>().ok()? / 1000.)),
        "memory": { "total": meminfo(&mem, "MemTotal"), "available": meminfo(&mem, "MemAvailable") },
        "disk": disk("/data"),
    })
}

/// Runs the `lsctl` installed next to this binary.
fn lsctl(args: &[&str]) -> Result<String, RpcError> {
    let failed = |e: String| RpcError::new(RpcError::INTERNAL, format!("lsctl: {e}"));
    let exe = std::env::current_exe().map_err(|e| failed(e.to_string()))?;
    let out = Command::new(exe.with_file_name("lsctl"))
        .args(args)
        .output()
        .map_err(|e| failed(e.to_string()))?;
    if !out.status.success() {
        let text = String::from_utf8_lossy(&out.stderr);
        // Hints may precede the reason.
        return Err(RpcError::refused(
            text.trim().lines().last().unwrap_or("failed"),
        ));
    }
    Ok(String::from_utf8_lossy(&out.stdout).into_owned())
}

fn usb_status(text: &str) -> Value {
    let get = |key: &str| {
        text.lines()
            .find_map(|l| l.strip_prefix(key)?.strip_prefix('='))
    };
    json!({ "host_on_boot": get("host_on_boot") == Some("true"), "role": get("role") })
}

pub fn usb() -> RpcResult {
    Ok(usb_status(&lsctl(&["usb", "status"])?))
}

pub fn usb_set(host: bool) -> RpcResult {
    lsctl(&["usb", "host", if host { "on" } else { "off" }])?;
    usb()
}

pub fn mcp_list() -> RpcResult {
    serde_json::from_str(&lsctl(&["mcp", "list"])?)
        .map_err(|e| RpcError::new(RpcError::INTERNAL, format!("lsctl mcp list: {e}")))
}

pub fn mcp_enable(name: &str, on: bool) -> RpcResult {
    if name.is_empty() || name.starts_with('-') {
        return Err(RpcError::bad_params("bad server name"));
    }
    lsctl(&["mcp", if on { "enable" } else { "disable" }, name])?;
    mcp_list()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_what_the_system_prints() {
        let mem = "MemTotal:        2010 kB\nMemAvailable:    5 kB\n";
        assert_eq!(meminfo(mem, "MemTotal"), Some(2010 * 1024));
        assert_eq!(meminfo(mem, "Mem"), None);
        assert_eq!(
            usb_status("host_on_boot=true\nrole=device\n"),
            json!({ "host_on_boot": true, "role": "device" })
        );
    }
}
