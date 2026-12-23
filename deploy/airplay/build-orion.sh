#!/bin/sh
# Build the AirPlay 2 runtime in the same local Alpine/aarch64 Lima VM as TCNG.
# Reuse its musl loader, FFmpeg and, importantly, Orion's patched dmix ABI.
set -eu
ROOT=$(CDPATH='' cd "$(dirname "$0")/../.." && pwd)
OUT=$ROOT/target/airplay
VM=tidal-build
mkdir -p "$OUT"
checkout() {
  dir=$OUT/$1
  if [ ! -d "$dir/.git" ]; then
    git clone --quiet --depth 1 --branch "$2" "https://github.com/mikebrady/$1.git" "$dir"
  fi
  [ "$(git -C "$dir" rev-parse HEAD)" = "$3" ] || {
    echo "$dir: expected $1 $2 at $3" >&2; exit 1
  }
  git -C "$dir" archive --prefix="$1/" --format=tar.gz -o "$OUT/$1.tgz" "$3"
}
checkout shairport-sync 5.8.2 28b969a4137090d59c7fc8c18c2e1665d6ef7822
checkout nqptp 1.2.9 ab8fb67483411640fd7f1e193889482f2421c37c
limactl start --tty=false "$VM" >/dev/null 2>&1 || limactl shell "$VM" -- true
work=$(limactl shell "$VM" -- mktemp -d /tmp/ls-airplay.XXXXXX)
trap 'limactl shell "$VM" -- rm -rf "$work"' EXIT
for archive in shairport-sync.tgz nqptp.tgz; do
  limactl copy "$OUT/$archive" "$VM:$work/$archive"
done
for config in asound.conf shairport-sync.conf shairport-metadata.patch shairport-orion.patch \
              shairport-startup.patch shairport-realtime.patch orion-setup.h test-setup.c; do
  limactl copy "$ROOT/deploy/airplay/$config" "$VM:$work/$config"
done
limactl shell "$VM" -- sh -seu -- "$work" <<'BUILD'
cd "$1"
sudo apk add --no-cache build-base patch autoconf automake libtool pkgconf linux-headers patchelf \
  openssl-dev ffmpeg-dev avahi-dev alsa-lib-dev glib-dev libplist-dev libplist-util \
  libsodium-dev util-linux-dev libgcrypt-dev xxd soxr-dev popt-dev libconfig-dev
cc -Wall -Wextra -Werror test-setup.c -o test-setup $(pkg-config --cflags --libs libplist-2.0)
./test-setup
mkdir -p package/lib package/licenses
for name in nqptp shairport-sync; do
  tar xzf "$name.tgz"
  (
    cd "$name"
    autoreconf -fi
    if [ "$name" = nqptp ]; then
      # Orion presents zero-address tunnel devices before the Wi-Fi card.
      # Use the same physical address as the receiver for the PTP clock ID.
      sed -i 's/strcmp(ifa->ifa_name, "lo") != 0/strcmp(ifa->ifa_name, "wlan0") == 0/' nqptp-utilities.c
      grep -q 'strcmp(ifa->ifa_name, "wlan0") == 0' nqptp-utilities.c
      ./configure
    else
      patch -p1 < ../shairport-metadata.patch
      patch -p1 < ../shairport-orion.patch
      patch -F0 -p1 < ../shairport-startup.patch
      patch -F0 -p1 < ../shairport-realtime.patch
      cp ../orion-setup.h .
      LDFLAGS="-Wl,-z,stack-size=2097152" ./configure --with-alsa --with-avahi --with-soxr \
        --with-ssl=openssl --with-airplay-2 --with-dbus-interface --with-mpris-interface --with-mrp-relay
    fi
    make -j4
    ./"$name" -V
    cp "$name" ../package/
    cp COPYING "../package/licenses/$name"
  )
done
cp -R shairport-sync/LICENSES package/licenses/
# Only these dependencies are missing from tidal-station3 0.2.0 (Alpine 3.24).
ldd shairport-sync/shairport-sync > dependencies
for lib in libblkid.so.1 libconfig.so.15 libeconf.so.0 libgcrypt.so.20 libgio-2.0.so.0 \
  libglib-2.0.so.0 libgmodule-2.0.so.0 libgobject-2.0.so.0 libgpg-error.so.0 libmount.so.1 \
  libpcre2-8.so.0 libplist-2.0.so.4 libpopt.so.0 libuuid.so.1; do
  cp -L "$(awk -v name="$lib" '$1 == name {print $3}' dependencies)" "package/lib/$lib"
done
cp ./*.conf package/
cd package
tidal=/data/local/opt/tidal-connect/lib
for name in shairport-sync nqptp; do
  strip "$name"
  patchelf --set-interpreter "$tidal/ld-musl-aarch64.so.1" \
    --set-rpath "\$ORIGIN/lib:$tidal" "$name"
done
tar czf ../airplay.tar.gz .
BUILD
limactl copy "$VM:$work/airplay.tar.gz" "$OUT/airplay.tar.gz"
shasum -a 256 "$OUT/airplay.tar.gz"
