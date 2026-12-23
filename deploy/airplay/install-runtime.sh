#!/bin/sh
# Install only the receiver runtime. Does not change airplay.json or restart audio.
# Usage: deploy/airplay/install-runtime.sh [-p port -i identity] root@station
set -eu
ROOT=$(CDPATH='' cd "$(dirname "$0")/../.." && pwd)
pkg=$ROOT/target/airplay/airplay.tar.gz
[ -s "$pkg" ] || { echo "Run deploy/airplay/build-orion.sh first" >&2; exit 1; }
sum=$(gzip -dc "$pkg" | shasum -a 256 | cut -d' ' -f1)
gzip -dc "$pkg" | ssh -o BatchMode=yes "$@" "set -eu
  cd /data/librestation
  umask 077
  test -x /data/local/opt/tidal-connect/lib/ld-musl-aarch64.so.1
  test -s /data/local/opt/tidal-connect/etc/asound.conf
  tmp=airplay-upload-\$\$
  mkdir \"\$tmp\"
  trap 'rm -rf \"\$tmp\"' EXIT
  cat > \"\$tmp/pkg\"
  echo '$sum  '\"\$tmp/pkg\" | sha256sum -c -
  mkdir \"\$tmp/files\"
  tar xof \"\$tmp/pkg\" -C \"\$tmp/files\"
  \"\$tmp/files/nqptp\" -V
  \"\$tmp/files/shairport-sync\" -V
  if [ ! -d airplay-$sum ]; then mv \"\$tmp/files\" airplay-$sum; fi
  ln -s airplay-$sum \"\$tmp/current\"
  mv -fT \"\$tmp/current\" airplay
"
