#!/bin/sh
# Copies binaries and configs to /data/librestation on the station, then makes it boot
# librestation instead of stock Quasar (deploy/init/enable.sh: changes /etc/init.d only when
# something differs; back to stock: deploy/rollback.sh). Restarts nothing that already runs.
# Requires the release build:
#   cargo zigbuild --release --target aarch64-unknown-linux-gnu.2.36 --workspace
set -eu
ROOT=$(cd "$(dirname "$0")/.." && pwd)
BIN=$ROOT/target/aarch64-unknown-linux-gnu/release
# Usage: deploy/install.sh <ssh target>, e.g. root@<station> (port and key from your ssh config).
SSH="ssh -o BatchMode=yes ${1:?usage: $0 <ssh target, e.g. root@station>}"
$SSH 'mkdir -p /data/librestation/bin /data/librestation/etc /data/librestation/init /data/librestation/var /data/librestation/wakeword'

# put <local file> <remote path> [mode]: uploads to <remote>.new, checks the MD5 there, then
# renames over the target — an interrupted or truncated upload never replaces a good file
# (a half-written maind.json or supervise.sh would break the next start, BLE access included).
put() {
  sum=$(md5 -q "$1" 2>/dev/null || md5sum "$1" | cut -d' ' -f1)
  $SSH "set -e; t='$2'; cat > \"\$t.new\"
    if [ \"\$(md5sum < \"\$t.new\" | cut -d' ' -f1)\" != '$sum' ]; then rm -f \"\$t.new\"; echo \"\$t: upload corrupted\" >&2; exit 1; fi
    chmod ${3:-644} \"\$t.new\"; sync; mv -f \"\$t.new\" \"\$t\"" < "$1"
}

for b in ls-bled ls-maind mediad ambilightd llmd tidal-adapter lsctl; do
  put "$BIN/$b" "/data/librestation/bin/$b" 755
done
put "$ROOT/deploy/config/daemons" /data/librestation/etc/daemons
for c in "$ROOT"/deploy/config/*.json; do
  put "$c" "/data/librestation/etc/$(basename "$c")"
done
# Vendor-derived (stock launch.json without maind): kept out of git, uploaded when present.
[ -f "$ROOT/deploy/private/launch-no-maind.json" ] &&
  put "$ROOT/deploy/private/launch-no-maind.json" /data/librestation/etc/launch-no-maind.json
put "$ROOT/deploy/quasar/quasar-no-maind.sh" /data/librestation/init/quasar-no-maind.sh 755
for f in supervise.sh S41ls-bled S96librestation llmd-proxy.sh enable.sh rollback.sh; do
  put "$ROOT/deploy/init/$f" "/data/librestation/init/$f" 755
done
for w in "$ROOT"/deploy/wakeword/*.tflite "$ROOT"/deploy/wakeword/*.json; do
  [ -f "$w" ] && put "$w" "/data/librestation/wakeword/$(basename "$w")"
done
# llmd reaches OpenAI through TIDAL's proxy, filled in on the station (credentials stay there).
$SSH 'sh /data/librestation/init/llmd-proxy.sh'
$SSH 'ls -la /data/librestation/bin'
$SSH 'sh /data/librestation/init/enable.sh'
