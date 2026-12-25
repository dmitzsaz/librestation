#!/bin/sh
# Makes the station boot librestation instead of stock Quasar; run by deploy/install.sh after the
# upload. Idempotent: the read-only rootfs is remounted only when something differs. The OTA
# block (/system/vendor/quasar/device_ota_update.sh from the root script) is not ours: left alone.
B=/data/librestation/init
same() { [ -f "$2" ] && [ "$(md5sum < "$1")" = "$(md5sum < "$2")" ]; }

# With Quasar off, the way back in is SSH (S99zdropbear from the root script) and ADB (started
# by S96librestation via adb-up.sh). Never switch while either is missing: a station once
# rebooted into a Dropbear that did not start (a stale PID file) and was lost for good.
if [ -e /etc/init.d/S97quasar ]; then
  if ! /etc/init.d/S99zdropbear status >/dev/null 2>&1; then
    echo "enable: refusing to turn Quasar off: /etc/init.d/S99zdropbear has no working 'status'" >&2
    echo "        (old autostart, or Dropbear not listening). Rerun the root script first." >&2
    exit 1
  fi
  # Retail firmware uses /data/quasar/…, factory images /data/quasar_….
  if [ ! -e /data/quasar/activate_adb_quasmodrom ] &&
    [ ! -e /data/quasar_activate_adb_quasmodrom ]; then
    echo "enable: refusing to turn Quasar off: no ADB marker (/data/quasar*activate_adb*)" >&2
    exit 1
  fi
  # And adbd really serves 5555 now (TCP 0x15B3 in LISTEN), not just a marker on disk.
  if ! cat /proc/net/tcp /proc/net/tcp6 2>/dev/null |
    awk '$2 ~ /:15B3$/ && $4 == "0A" { f = 1 } END { exit !f }'; then
    echo "enable: refusing to turn Quasar off: nothing listens on ADB port 5555" >&2
    exit 1
  fi
fi

need=
for f in S96librestation S41ls-bled; do
  [ -x "$B/$f" ] || { echo "enable: missing $B/$f" >&2; exit 1; }
  same "$B/$f" "/etc/init.d/$f" || need=1
done
switch=
[ -e /etc/init.d/S97quasar ] && switch=1 && need=1
[ -n "$need" ] || { echo "boot: librestation, stock Quasar off (no change)"; exit 0; }

scripts="S96librestation S41ls-bled"
undo() { # nothing half-installed: an update keeps the old scripts, a switch keeps stock Quasar
  echo "enable: $1; the station boots as before" >&2
  for f in $scripts; do
    rm -f "/etc/init.d/$f.new"
    [ -z "$switch" ] || rm -f "/etc/init.d/$f"
  done
  sync
  mount -o remount,ro /
  exit 1
}
mount -o remount,rw / || { echo "enable: cannot remount / read-write" >&2; exit 1; }
for f in $scripts; do
  cp "$B/$f" "/etc/init.d/$f.new" && chmod 755 "/etc/init.d/$f.new" &&
    same "$B/$f" "/etc/init.d/$f.new" || undo "cannot write /etc/init.d/$f"
done
for f in $scripts; do
  mv -f "/etc/init.d/$f.new" "/etc/init.d/$f" || undo "cannot replace /etc/init.d/$f"
done
echo "boot: librestation scripts updated"
if [ -n "$switch" ]; then
  mv -f /etc/init.d/S97quasar /etc/init.d/off.S97quasar || undo "cannot disable stock Quasar"
  echo "boot: stock Quasar disabled"
fi
sync
mount -o remount,ro / || echo "enable: / stays read-write until reboot" >&2

if [ -n "$switch" ]; then
  # Quasar was running: hand the hardware over now instead of at the next boot.
  /system/vendor/quasar/q stop >/dev/null 2>&1
  /etc/init.d/S41ls-bled start
  /etc/init.d/S96librestation start
  i=0
  until /data/librestation/bin/lsctl maind volume.get >/dev/null 2>&1; do
    i=$((i + 1))
    if [ $i -ge 15 ]; then
      echo "enable: ls-maind does not answer, see /data/librestation/log;" >&2
      echo "        back to stock Quasar: deploy/rollback.sh <ssh target>" >&2
      exit 1
    fi
    sleep 1
  done
  echo "running: librestation"
fi
