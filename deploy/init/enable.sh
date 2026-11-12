#!/bin/sh
# Makes the station boot librestation instead of stock Quasar; run by deploy/install.sh after the
# upload. Idempotent: the read-only rootfs is remounted only when something differs. The OTA
# block (/system/vendor/quasar/device_ota_update.sh from the root script) is not ours: left alone.
B=/data/librestation/init
same() { [ -f "$2" ] && [ "$(md5sum < "$1")" = "$(md5sum < "$2")" ]; }

need=
for f in S96librestation S41ls-bled; do
  [ -x "$B/$f" ] || { echo "enable: missing $B/$f" >&2; exit 1; }
  same "$B/$f" "/etc/init.d/$f" || need=1
done
switch=
[ -e /etc/init.d/S97quasar ] && switch=1 && need=1
[ -n "$need" ] || { echo "boot: librestation, stock Quasar off (no change)"; exit 0; }

mount -o remount,rw / || { echo "enable: cannot remount / read-write" >&2; exit 1; }
for f in S96librestation S41ls-bled; do
  if ! same "$B/$f" "/etc/init.d/$f"; then
    cp "$B/$f" "/etc/init.d/$f.new" && chmod 755 "/etc/init.d/$f.new" &&
      mv -f "/etc/init.d/$f.new" "/etc/init.d/$f" && echo "boot: /etc/init.d/$f updated"
  fi
done
if [ -n "$switch" ]; then
  mv -f /etc/init.d/S97quasar /etc/init.d/off.S97quasar && echo "boot: stock Quasar disabled"
fi
sync
mount -o remount,ro / || echo "enable: / stays read-write until reboot" >&2

if [ -n "$switch" ]; then
  # Quasar was running: hand the hardware over now instead of at the next boot.
  /system/vendor/quasar/q stop >/dev/null 2>&1
  /etc/init.d/S41ls-bled start
  /etc/init.d/S96librestation start
  echo "running: librestation"
fi
