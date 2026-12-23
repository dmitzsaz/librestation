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

# put <local file> <remote path> [mode] [seed] skips existing files in seed mode.
# Otherwise it uploads to a private file beside the target, checks the MD5, then
# renames over the target — an interrupted or truncated upload never replaces a good file
# (a half-written maind.json or supervise.sh would break the next start, BLE access included).
put() {
  sum=$(md5 -q "$1" 2>/dev/null || md5sum "$1" | cut -d' ' -f1)
  $SSH "set -e; t='$2'
    if [ '${4:-replace}' = seed ] && [ -e \"\$t\" ]; then exit 0; fi
    umask 077
    tmp=\$(mktemp \"\$t.new.XXXXXX\")
    trap 'rm -f \"\$tmp\"' EXIT
    cat > \"\$tmp\"
    if [ \"\$(md5sum < \"\$tmp\" | cut -d' ' -f1)\" != '$sum' ]; then echo \"\$t: upload corrupted\" >&2; exit 1; fi
    chmod ${3:-644} \"\$tmp\"; sync; mv -f \"\$tmp\" \"\$t\"" < "$1"
}

for b in ls-bled ls-maind mediad ambilightd llmd hassd tidal-adapter airplay-adapter auvren-adapter lsctl ls-httpd ls-radiod; do
  put "$BIN/$b" "/data/librestation/bin/$b" 755
done
put "$ROOT/deploy/init/ls-radio" /data/librestation/bin/ls-radio 755
# Split existing device settings on the station, before seeding missing files.
$SSH '/data/librestation/bin/lsctl migrate /data/librestation/etc'
put "$ROOT/deploy/config/daemons" /data/librestation/etc/daemons
for c in "$ROOT"/deploy/config/*.json; do
  name=$(basename "$c")
  case "$name" in
    hassd.json|mcp.json|auvren.json|*-observe.json|*-test.json) continue ;; # The station owns its private keys and tokens.
    usb.json|mediad.json|maind.json|llmd.json|airplay.json|httpd.json) put "$c" "/data/librestation/etc/$name" 600 seed ;;
    *) put "$c" "/data/librestation/etc/$name" ;;
  esac
done
for f in supervise.sh adb-up.sh S41ls-bled S96librestation llmd-proxy.sh enable.sh rollback.sh; do
  put "$ROOT/deploy/init/$f" "/data/librestation/init/$f" 755
done
# A public checkout seeds missing files only. It must not replace a personalised
# model on the device or leave its verifier pointing at different weights.
wake=/data/librestation/wakeword
for w in "$ROOT"/deploy/wakeword/default/*.json "$ROOT"/deploy/wakeword/default/*.tflite; do
  put "$w" "$wake/$(basename "$w")" 644 seed
done
for w in "$ROOT"/deploy/wakeword/*.tflite; do
  [ -f "$w" ] || continue
  name=$(basename "$w" .tflite)
  put "$w" "$wake/$name.tflite" 600
  for ext in json verify.json; do
    file="${w%.tflite}.$ext"
    if [ -f "$file" ]; then put "$file" "$wake/$name.$ext" 600; fi
  done
done
# llmd reaches OpenAI through TIDAL's proxy, filled in on the station (credentials stay there).
$SSH 'sh /data/librestation/init/llmd-proxy.sh'
$SSH 'ls -la /data/librestation/bin'
$SSH 'sh /data/librestation/init/enable.sh'
