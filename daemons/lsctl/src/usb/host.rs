//! Orion (Amlogic A5). The original OTG driver uses the ID pin and only reads
//! otg_device at probe for fixed roles. Keep its IRQ and regulators intact.
//! A temporary host-only node asks the same kernel driver to start the DRD host.
//! No changes to the boot DTB, PD controller, VBUS GPIO or disk contents.
use super::Result;
use std::fs;
use std::io::Write;
use std::path::Path;
use std::time::Duration;

const DT: &str = "firmware/devicetree/base";
const OTG: &str = "soc/crg20otg@fe03a000";
const COMPATIBLE: &str = "amlogic, amlogic-crg-otg-v2";
const PHY: [(&str, u32); 4] = [
    ("usb2-phy-reg", 0xfe03a000),
    ("usb2-phy-reg-size", 0x80),
    ("usb3-phy-reg", 0xfe03a080),
    ("usb3-phy-reg-size", 0x20),
];
const FLAG: &str = "module/phy_aml_crg_drd_otg_v2/parameters/otg_device";
const UDC: &str = "fdd00000.crgudc2";
const DRD: &str = "fdd00000.crg2drd";
const DEVICE_DRIVER: &str = "bus/platform/drivers/crg_udc";
const HOST_DRIVER: &str = "bus/platform/drivers/crg_drd_otg";
const STOCK_OTG: &str = "bus/platform/drivers/amlogic-crg-otg-v2/soc:crg20otg@fe03a000";
const OVERLAY: &str = "kernel/config/device-tree/overlays/librestation-usb-host";

const DTBO: &[u8] = include_bytes!("orion-host.dtbo");

pub(super) fn role(sys: &Path) -> &'static str {
    if sys.join(HOST_DRIVER).join(DRD).is_dir() && sys.join("bus/usb/devices/usb1").is_dir() {
        "host"
    } else if sys.join("class/udc").join(UDC).is_dir() {
        "device"
    } else {
        "unknown"
    }
}

fn read(path: impl AsRef<Path>) -> Result<Vec<u8>> {
    let path = path.as_ref();
    fs::read(path).map_err(|e| format!("{}: {e}", path.display()).into())
}

fn host_bound(sys: &Path) -> Result<bool> {
    Ok(sys
        .join("bus/platform/devices")
        .join(DRD)
        .join("driver")
        .try_exists()?
        || fs::read_dir(sys.join("bus/usb/devices"))?.next().is_some())
}

fn check(sys: &Path) -> Result<()> {
    let dt = sys.join(DT);
    let otg = dt.join(OTG);
    if !read(dt.join("compatible"))?
        .split(|&c| c == 0)
        .any(|s| s == b"yandex,orion")
        || read(otg.join("compatible"))?.strip_suffix(&[0]) != Some(COMPATIBLE.as_bytes())
        || read(otg.join("controller-type"))? != 3u32.to_be_bytes()
        || otg.join("gpio-vbus-power").try_exists()?
        || !sys.join(STOCK_OTG).is_dir()
    {
        return Err("unsupported board or USB controller".into());
    }
    for (name, value) in PHY {
        if read(otg.join(name))? != value.to_be_bytes() {
            return Err(format!("unexpected Orion {name}").into());
        }
    }
    if !sys.join(DEVICE_DRIVER).join(UDC).is_dir() || host_bound(sys)? {
        return Err("unexpected USB driver state".into());
    }
    let udc = sys.join("class/udc").join(UDC);
    if read(udc.join("state"))?.trim_ascii() != b"not attached"
        || !read(udc.join("function"))?.trim_ascii().is_empty()
    {
        return Err("USB gadget is in use, leaving it connected".into());
    }
    Ok(())
}

fn write(path: &Path, data: &[u8]) -> Result<()> {
    fs::OpenOptions::new()
        .write(true)
        .open(path)
        .and_then(|mut f| f.write_all(data))
        .map_err(|e| format!("{}: {e}", path.display()))?;
    Ok(())
}

pub(super) fn enable(sys: &Path) -> Result<()> {
    if role(sys) == "host" {
        return Ok(());
    }
    check(sys)?;
    let dir = sys.join(OVERLAY);
    let flag = sys.join(FLAG);
    let old = read(&flag)?;
    if old.trim_ascii() != b"Y" {
        return Err("unexpected otg_device setting, leaving USB untouched".into());
    }
    // Exclusive create: never change or delete an overlay we didn't create.
    fs::create_dir(&dir).map_err(|e| format!("{}: {e}", dir.display()))?;
    let mut switched = false;
    let result = (|| -> Result<()> {
        write(&dir.join("dtbo"), DTBO)?;
        if read(dir.join("dtbo"))? != DTBO || read(dir.join("status"))?.trim_ascii() != b"0" {
            return Err("USB overlay readback mismatch".into());
        }
        check(sys)?;
        write(&flag, b"N\n")?;
        switched = true;
        write(&sys.join(DEVICE_DRIVER).join("unbind"), UDC.as_bytes())?;
        if sys
            .join("bus/platform/devices")
            .join(UDC)
            .join("driver")
            .try_exists()?
        {
            return Err("USB gadget still bound".into());
        }
        write(&dir.join("status"), b"1\n")?;
        for _ in 0..40 {
            if role(sys) == "host" {
                return Ok(());
            }
            std::thread::sleep(Duration::from_millis(100));
        }
        Err("USB host controller did not start".into())
    })();
    if let Err(e) = result {
        let recovery = if switched {
            rollback(sys, &old)
        } else {
            fs::remove_dir(dir).map_err(Into::into)
        };
        if let Err(restore) = recovery {
            return Err(format!("{e}. USB recovery failed: {restore}").into());
        }
        return Err(e);
    }
    Ok(())
}

fn rollback(sys: &Path, old: &[u8]) -> Result<()> {
    let host = sys.join(HOST_DRIVER);
    let gadget = sys.join(DEVICE_DRIVER);
    let dir = sys.join(OVERLAY);
    if host.join(DRD).is_dir() {
        write(&host.join("unbind"), DRD.as_bytes())?;
    }
    if host_bound(sys)? {
        return Err("host still bound, skipping gadget rebind".into());
    }
    if read(dir.join("status"))?.trim_ascii() == b"1" {
        write(&dir.join("status"), b"0\n")?;
    }
    // Removing an inactive configfs directory can fail independently of restoring the UDC.
    let cleanup = fs::remove_dir(dir);
    write(&sys.join(FLAG), old)?;
    if !gadget.join(UDC).is_dir() {
        write(&gadget.join("bind"), UDC.as_bytes())?;
    }
    cleanup?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn embedded_overlay_matches_source_when_dtc_is_available() {
        let compiled = std::process::Command::new("dtc")
            .args(["-I", "dts", "-O", "dtb", "src/usb/orion-host.dts"])
            .output();
        match compiled {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => (),
            Err(e) => panic!("dtc: {e}"),
            Ok(out) => {
                assert!(
                    out.status.success(),
                    "{}",
                    String::from_utf8_lossy(&out.stderr)
                );
                assert_eq!(out.stdout, DTBO, "rebuild orion-host.dtbo");
            }
        }
    }

    fn orion(sys: &Path) {
        let dt = sys.join(DT);
        let otg = dt.join(OTG);
        let udc = sys.join("class/udc").join(UDC);
        for dir in [
            otg.clone(),
            udc.clone(),
            sys.join(STOCK_OTG),
            sys.join(DEVICE_DRIVER).join(UDC),
            sys.join("bus/usb/devices"),
            sys.join(FLAG).parent().unwrap().to_owned(),
            sys.join(OVERLAY).parent().unwrap().to_owned(),
        ] {
            fs::create_dir_all(dir).unwrap();
        }
        fs::write(dt.join("compatible"), b"yandex,orion-pvt\0yandex,orion\0").unwrap();
        fs::write(otg.join("compatible"), format!("{COMPATIBLE}\0")).unwrap();
        fs::write(otg.join("controller-type"), 3u32.to_be_bytes()).unwrap();
        for (name, value) in PHY {
            fs::write(otg.join(name), value.to_be_bytes()).unwrap();
        }
        fs::write(udc.join("state"), "not attached\n").unwrap();
        fs::write(udc.join("function"), "\n").unwrap();
        fs::write(sys.join(FLAG), "Y\n").unwrap();
    }

    #[test]
    fn active_host_is_left_running() {
        let root = tempfile::tempdir().unwrap();
        let sys = root.path();
        assert_eq!(role(sys), "unknown");
        fs::create_dir_all(sys.join(HOST_DRIVER).join(DRD)).unwrap();
        fs::create_dir_all(sys.join("bus/usb/devices/usb1")).unwrap();
        assert_eq!(role(sys), "host");
        enable(sys).unwrap();
        assert!(!sys.join(OVERLAY).exists());
    }

    #[test]
    fn refuse_busy_gadget_foreign_board_or_incompatible_phy() {
        let root = tempfile::tempdir().unwrap();
        let sys = root.path();
        orion(sys);
        assert_eq!(role(sys), "device");
        check(sys).unwrap();
        let udc = sys.join("class/udc").join(UDC);
        let dt = sys.join(DT);
        for (file, value) in [
            (udc.join("state"), "configured"),
            (udc.join("function"), "adb"),
            (dt.join("compatible"), "yandex,other"),
            (dt.join(OTG).join("usb2-phy-reg"), "????"),
        ] {
            let old = read(&file).unwrap();
            fs::write(&file, value).unwrap();
            assert!(check(sys).is_err());
            fs::write(&file, old).unwrap();
        }
        check(sys).unwrap();
    }

    #[test]
    fn failed_overlay_upload_leaves_gadget_alone_and_preserves_foreign_overlay() {
        let root = tempfile::tempdir().unwrap();
        let sys = root.path();
        orion(sys);
        let dir = sys.join(OVERLAY);
        // An ordinary directory lacks configfs's dtbo endpoint.
        assert!(enable(sys).unwrap_err().to_string().contains("dtbo"));
        assert!(!dir.exists());
        fs::create_dir(&dir).unwrap();
        assert!(enable(sys).is_err());
        assert!(dir.is_dir());
        assert_eq!(read(sys.join(FLAG)).unwrap(), b"Y\n");
    }

    #[test]
    fn recover_device_even_if_inactive_overlay_directory_cannot_be_removed() {
        let root = tempfile::tempdir().unwrap();
        let sys = root.path();
        orion(sys);
        let gadget = sys.join(DEVICE_DRIVER);
        fs::remove_dir(gadget.join(UDC)).unwrap();
        fs::write(gadget.join("bind"), "").unwrap();
        fs::write(sys.join(FLAG), "N\n").unwrap();
        fs::create_dir(sys.join(OVERLAY)).unwrap();
        let status = sys.join(OVERLAY).join("status");
        fs::write(&status, "1\n").unwrap();
        // A regular file prevents rmdir, unlike a configfs attribute.
        assert!(rollback(sys, b"Y\n").is_err());
        assert_eq!(read(status).unwrap(), b"0\n");
        assert_eq!(read(sys.join(FLAG)).unwrap(), b"Y\n");
        assert_eq!(read(gadget.join("bind")).unwrap(), UDC.as_bytes());
    }
}
