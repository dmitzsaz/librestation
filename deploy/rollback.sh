#!/bin/sh
# Returns the station to stock Quasar; Yandex OTA updates stay blocked (see deploy/init/rollback.sh).
#   deploy/rollback.sh <ssh target>      e.g. root@<station> (port and key from your ssh config)
# Runs detached on the station, so a dropped connection cannot leave it half done.
set -eu
T=${1:?usage: $0 <ssh target, e.g. root@station>}
ssh -o BatchMode=yes "$T" '
  [ -x /data/librestation/init/rollback.sh ] || { echo "no rollback.sh on the station" >&2; exit 1; }
  log=/data/librestation/var/rollback.log
  rm -f "$log"
  nohup sh -c "sh /data/librestation/init/rollback.sh; echo exit \$?" > "$log" 2>&1 < /dev/null &
  i=0
  until grep -q "^exit " "$log" 2>/dev/null || [ $i -ge 90 ]; do sleep 1; i=$((i + 1)); done
  cat "$log"
  grep -q "^exit 0$" "$log" || { echo "rollback did not finish, see $log on the station" >&2; exit 1; }'
