#!/bin/sh
# Brings network ADB (port 5555) up without Quasar; S96librestation runs it when Quasar is off.
# 1. `activate_adb.sh check`, as stock onboot.sh does at every boot.
# 2. Still nothing on 5555: `activate_adb.sh --quasmodrom activate --network`, the command
#    Quasar runs when its config enables adb (quasar.cfg, adbd.quasmodromNetworkActivateCmd).
# Prints one line per step (S96 appends it to log/adb.log); exit 0 only when 5555 listens.
Q=/system/vendor/quasar
export PATH=$Q:$PATH LD_LIBRARY_PATH=$Q:$Q/libs

# TCP 5555 (0x15B3) in LISTEN; /proc, as BusyBox here has no netstat.
adb_listening() {
  cat /proc/net/tcp /proc/net/tcp6 2> /dev/null |
    awk '$2 ~ /:15B3$/ && $4 == "0A" { f = 1 } END { exit !f }'
}

wait_listening() {
  i=0
  while ! adb_listening && [ "$i" -lt "$1" ]; do
    sleep 1
    i=$((i + 1))
  done
  adb_listening
}

say() { echo "$(date '+%Y-%m-%d %H:%M:%S') adb-up: $*"; }

[ -x "$Q/activate_adb.sh" ] || { say "no $Q/activate_adb.sh"; exit 1; }
if adb_listening; then
  say "5555 already listening"
  exit 0
fi
(cd "$Q" && ./activate_adb.sh check) > /dev/null 2>&1
if wait_listening 5; then
  say "up after 'check'"
  exit 0
fi
(cd "$Q" && ./activate_adb.sh --quasmodrom activate --network) > /dev/null 2>&1
if wait_listening 5; then
  say "up after 'activate --network' ('check' alone did not start it)"
  exit 0
fi
say "FAILED: nothing listens on 5555 (adbd: $(pidof adbd || echo not running)); see /data/quasar/quasar_adb.log"
exit 1
