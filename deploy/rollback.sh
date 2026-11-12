#!/bin/sh
# Returns the station to stock Quasar; Yandex OTA updates stay blocked (see deploy/init/rollback.sh).
#   deploy/rollback.sh <ssh target>      e.g. root@<station> (port and key from your ssh config)
# Runs detached on the station, so a dropped connection cannot leave it half done.
set -eu
T=${1:?usage: $0 <ssh target, e.g. root@station>}
ssh -o BatchMode=yes "$T" '
  [ -x /data/librestation/init/rollback.sh ] || { echo "no rollback.sh on the station" >&2; exit 1; }
  nohup sh /data/librestation/init/rollback.sh > /data/librestation/var/rollback.log 2>&1 < /dev/null &
  sleep 8; cat /data/librestation/var/rollback.log'
