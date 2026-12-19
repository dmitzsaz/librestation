//! `ls-bled` — BLE gateway for Yandex Station 3 (Orion).
//!
//! Emergency and everyday access that does not depend on Wi-Fi, `ls-maind` or Quasar: a GATT
//! service that tunnels bytes to the local SSH server (`127.0.0.1:2222`, dropbear with
//! `-s -j -k`: key-only, no forwarding). The BLE link needs no pairing; SSH does the
//! authentication and encryption. Client: `tools/ble-ssh-proxy` as an ssh `ProxyCommand`.
//!
//! The Orion kernel has no RFCOMM and no BNEP (no serial port profile, no PAN), so GATT over LE
//! is the only Bluetooth transport available. The same GATT application is meant to host Wi-Fi
//! provisioning later.
//!
//! Usage: `ls-bled [--target 127.0.0.1:2222] [--adapter hci0] [--name LS-Orion]
//! [--fallback-target 127.0.0.1:2223 --fallback-cmd '<ssh server in the foreground>']`.
//! With `--fallback-cmd`, a session whose `--target` refuses the connection starts that command
//! (once) and goes to `--fallback-target` instead: BLE access survives a dead regular sshd.
//! Re-registers by itself when `bluetoothd` restarts.

mod relay;

use relay::Hub;
use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;
use zbus::blocking::{fdo::DBusProxy, Connection};
use zbus::names::BusName;
use zbus::zvariant::{self, ObjectPath, OwnedObjectPath, OwnedValue, Value};
use zbus::{fdo, interface};

/// SSH tunnel service and its two characteristics (client → station, station → client).
pub const SVC_UUID: &str = "6c730001-5b9e-4d84-9f57-0b1e5e7a0a01";
pub const RX_UUID: &str = "6c730002-5b9e-4d84-9f57-0b1e5e7a0a01";
pub const TX_UUID: &str = "6c730003-5b9e-4d84-9f57-0b1e5e7a0a01";

const APP: &str = "/org/librestation/gatt";
const SVC_PATH: &str = "/org/librestation/gatt/ssh";
const RX_PATH: &str = "/org/librestation/gatt/ssh/rx";
const TX_PATH: &str = "/org/librestation/gatt/ssh/tx";
const ADV_PATH: &str = "/org/librestation/adv0";

type Options = HashMap<String, OwnedValue>;

fn device(o: &Options) -> String {
    match o.get("device").map(|v| &**v) {
        Some(Value::ObjectPath(p)) => p.to_string(),
        _ => String::new(),
    }
}

fn mtu(o: &Options) -> u16 {
    match o.get("mtu").map(|v| &**v) {
        Some(Value::U16(m)) => *m,
        _ => 23,
    }
}

fn failed(e: std::io::Error) -> fdo::Error {
    log::warn!("{e}");
    fdo::Error::Failed(e.to_string())
}

fn path(p: &'static str) -> OwnedObjectPath {
    ObjectPath::from_static_str_unchecked(p).into()
}

struct Service;

#[interface(name = "org.bluez.GattService1")]
impl Service {
    #[zbus(property, name = "UUID")]
    fn uuid(&self) -> String {
        SVC_UUID.into()
    }
    #[zbus(property)]
    fn primary(&self) -> bool {
        true
    }
}

struct Rx {
    hub: Arc<Hub>,
}

#[interface(name = "org.bluez.GattCharacteristic1")]
impl Rx {
    fn write_value(&self, value: Vec<u8>, options: Options) -> fdo::Result<()> {
        self.hub.write(&device(&options), &value).map_err(failed)
    }
    fn acquire_write(&self, options: Options) -> fdo::Result<(zvariant::OwnedFd, u16)> {
        let fd = self.hub.acquire_write(&device(&options)).map_err(failed)?;
        Ok((fd.into(), mtu(&options)))
    }
    #[zbus(property, name = "UUID")]
    fn uuid(&self) -> String {
        RX_UUID.into()
    }
    #[zbus(property)]
    fn service(&self) -> OwnedObjectPath {
        path(SVC_PATH)
    }
    #[zbus(property)]
    fn flags(&self) -> Vec<String> {
        vec!["write".into(), "write-without-response".into()]
    }
    /// Its presence tells BlueZ that `AcquireWrite` is implemented.
    #[zbus(property)]
    fn write_acquired(&self) -> bool {
        false
    }
}

struct Tx {
    hub: Arc<Hub>,
}

#[interface(name = "org.bluez.GattCharacteristic1")]
impl Tx {
    fn acquire_notify(&self, options: Options) -> fdo::Result<(zvariant::OwnedFd, u16)> {
        let m = mtu(&options);
        let fd = self
            .hub
            .acquire_notify(&device(&options), m)
            .map_err(failed)?;
        Ok((fd.into(), m))
    }
    fn start_notify(&self) -> fdo::Result<()> {
        Err(fdo::Error::NotSupported("use AcquireNotify".into()))
    }
    fn stop_notify(&self) -> fdo::Result<()> {
        Ok(())
    }
    #[zbus(property, name = "UUID")]
    fn uuid(&self) -> String {
        TX_UUID.into()
    }
    #[zbus(property)]
    fn service(&self) -> OwnedObjectPath {
        path(SVC_PATH)
    }
    #[zbus(property)]
    fn flags(&self) -> Vec<String> {
        vec!["notify".into()]
    }
    /// Its presence tells BlueZ that `AcquireNotify` is implemented.
    #[zbus(property)]
    fn notify_acquired(&self) -> bool {
        false
    }
}

struct Advert {
    name: String,
    /// Set when BlueZ drops the advertisement on its own (`Release`): register it again.
    released: Arc<std::sync::atomic::AtomicBool>,
}

#[interface(name = "org.bluez.LEAdvertisement1")]
impl Advert {
    fn release(&self) {
        log::warn!("advertisement released by BlueZ");
        self.released
            .store(true, std::sync::atomic::Ordering::SeqCst);
    }
    #[zbus(property, name = "Type")]
    fn kind(&self) -> String {
        "peripheral".into()
    }
    #[zbus(property, name = "ServiceUUIDs")]
    fn service_uuids(&self) -> Vec<String> {
        vec![SVC_UUID.into()]
    }
    /// Flags (3) + 128-bit UUID (18) + name (2 + 8) fit the 31-byte advertising payload.
    #[zbus(property)]
    fn local_name(&self) -> String {
        self.name.clone()
    }
    #[zbus(property)]
    fn discoverable(&self) -> bool {
        true
    }
}

/// What BlueZ currently holds of ours; both are retried independently, so a failed
/// advertisement never makes us re-register (and fail on) the already registered application.
#[derive(Default)]
struct Registered {
    app: bool,
    adv: bool,
}

fn register(conn: &Connection, adapter: &str, reg: &mut Registered) -> zbus::Result<()> {
    let adapter_path = format!("/org/bluez/{adapter}");
    let no_opts: HashMap<&str, Value> = HashMap::new();
    let call = |iface: &str, method: &str, obj: &'static str| -> zbus::Result<()> {
        let p = zbus::blocking::proxy::Builder::<zbus::blocking::Proxy>::new(conn)
            .destination("org.bluez")?
            .path(adapter_path.as_str())?
            .interface(iface)?
            .cache_properties(zbus::proxy::CacheProperties::No)
            .build()?;
        match p.call_method(
            method,
            &(ObjectPath::from_static_str_unchecked(obj), &no_opts),
        ) {
            Ok(_) => Ok(()),
            // Already ours (e.g. a reply lost on a timeout): that is success.
            Err(zbus::Error::MethodError(name, _, _))
                if name.as_str() == "org.bluez.Error.AlreadyExists" =>
            {
                Ok(())
            }
            Err(e) => Err(e),
        }
    };
    if !reg.app {
        call("org.bluez.GattManager1", "RegisterApplication", APP)?;
        reg.app = true;
    }
    if !reg.adv {
        call(
            "org.bluez.LEAdvertisingManager1",
            "RegisterAdvertisement",
            ADV_PATH,
        )?;
        reg.adv = true;
    }
    Ok(())
}

fn arg(args: &[String], name: &str, default: &str) -> String {
    args.iter()
        .position(|a| a == name)
        .and_then(|i| args.get(i + 1))
        .cloned()
        .unwrap_or_else(|| default.to_string())
}

fn run(args: &[String]) -> zbus::Result<()> {
    let target = arg(args, "--target", "127.0.0.1:2222");
    let adapter = arg(args, "--adapter", "hci0");
    let name = arg(args, "--name", "LS-Orion");
    // Own SSH server for when `--target` is down (see `relay::Fallback`).
    let fallback_target = arg(args, "--fallback-target", "127.0.0.1:2223");
    let fallback_cmd = arg(args, "--fallback-cmd", "");
    let hub = Hub::with_fallback(&target, &fallback_target, &fallback_cmd);

    let conn = Connection::system()?;
    let srv = conn.object_server();
    srv.at(APP, fdo::ObjectManager)?;
    srv.at(SVC_PATH, Service)?;
    srv.at(RX_PATH, Rx { hub: hub.clone() })?;
    srv.at(TX_PATH, Tx { hub: hub.clone() })?;
    let released = Arc::new(std::sync::atomic::AtomicBool::new(false));
    srv.at(
        ADV_PATH,
        Advert {
            name,
            released: released.clone(),
        },
    )?;
    log::info!("ssh tunnel service {SVC_UUID} → {target}");

    // (Re-)register whenever bluetoothd appears or restarts.
    let dbus = DBusProxy::new(&conn)?;
    let bluez = BusName::try_from("org.bluez")?;
    let mut registered_with: Option<String> = None;
    let mut seen_owner: Option<String> = None;
    let mut reg = Registered::default();
    loop {
        let owner = dbus
            .get_name_owner(bluez.clone())
            .ok()
            .map(|o| o.to_string());
        if owner != seen_owner {
            // A new (or no) bluetoothd knows nothing of us.
            if owner.is_none() && registered_with.is_some() {
                log::warn!("bluetoothd gone");
            }
            reg = Registered::default();
            registered_with = None;
            seen_owner = owner.clone();
        }
        if released.swap(false, std::sync::atomic::Ordering::SeqCst) {
            reg.adv = false;
            registered_with = None;
        }
        if owner.is_some() && registered_with.is_none() {
            match register(&conn, &adapter, &mut reg) {
                Ok(()) => {
                    log::info!(
                        "registered with bluetoothd {} on {adapter}",
                        owner.as_deref().unwrap_or("?")
                    );
                    registered_with = owner;
                }
                Err(e) => log::error!(
                    "register on {adapter} (app {}, adv {}): {e}; retrying",
                    reg.app,
                    reg.adv
                ),
            }
        }
        std::thread::sleep(Duration::from_secs(3));
    }
}

fn main() {
    ls_ipc::init_logging("bled");
    let args: Vec<String> = std::env::args().collect();
    if let Err(e) = run(&args) {
        log::error!("{e}");
        std::process::exit(1);
    }
}
