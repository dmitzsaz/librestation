#!/bin/sh
# Back to stock Quasar (deploy/rollback.sh runs this): stops librestation, removes its boot
# scripts, re-enables Quasar and starts it. Kept as is: the OTA block (Yandex updates stay off,
# so an update cannot wipe the root access), /data/librestation (files only, nothing runs),
# TIDAL Connect, Tailscale and dropbear.
/etc/init.d/S96librestation stop 2>/dev/null
/etc/init.d/S41ls-bled stop 2>/dev/null

mount -o remount,rw / || { echo "rollback: cannot remount / read-write" >&2; exit 1; }
rm -f /etc/init.d/S96librestation /etc/init.d/S41ls-bled
[ -e /etc/init.d/off.S97quasar ] && mv -f /etc/init.d/off.S97quasar /etc/init.d/S97quasar
sync
mount -o remount,ro / || echo "rollback: / stays read-write until reboot" >&2

if grep -q "OTA apply blocked" /system/vendor/quasar/device_ota_update.sh 2>/dev/null; then
  echo "OTA updates: still blocked"
else
  echo "WARNING: OTA updates are NOT blocked" >&2
fi
/etc/init.d/S97quasar start
echo "running: stock Quasar"
