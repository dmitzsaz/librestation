#!/bin/sh
# Builds the patched tidal-connect-ng (music API, docs/music-api.md) for the station: aarch64
# musl, in the Lima VM `tidal-build` (Alpine 3.24, the environment the installed tidal-station3
# package was built in). Only the binary changes — python, python-tidal and the libraries of the
# installed package stay — so the result replaces /data/local/opt/tidal-connect/bin/tidal-connect-ng.
#
#   deploy/tcng/build-orion.sh            → target/orion/tidal-connect-ng (+ .sha256, NEEDED list)
#
# Source: upstream resurekto/tidal-connect-ng (0BSD) at a pinned commit plus our patch
# third_party/tidal-connect-ng/music-api.patch; the upstream code itself is not in this repo.
#   TCNG_UPSTREAM=<git url or local clone>   where the pinned commit comes from (a local mirror
#                                             keeps the build working if upstream disappears)
#   TCNG_SRC=<dir>                            build this working tree as is (patch development)
# Tests run in the VM too (native aarch64 musl).
set -eu
HERE=$(CDPATH='' cd "$(dirname "$0")/../.." && pwd)
OUT=$HERE/target/orion
VM=${TCNG_VM:-tidal-build}
PREFIX=/data/local/opt/tidal-connect
UPSTREAM=${TCNG_UPSTREAM:-https://github.com/resurekto/tidal-connect-ng.git}
BASE_COMMIT=536268121d7bd7c890e592d01f0338787489f7c7
PATCH=$HERE/third_party/tidal-connect-ng/music-api.patch

mkdir -p "$OUT"
if [ -n "${TCNG_SRC:-}" ]; then
  SRC=$TCNG_SRC
else
  # Keep the checkout separate from the executable copied to $OUT/tidal-connect-ng.
  SRC=$OUT/tcng-upstream
  [ -d "$SRC/.git" ] || git clone -q "$UPSTREAM" "$SRC"
  git -C "$SRC" cat-file -e "$BASE_COMMIT^{commit}" 2>/dev/null || git -C "$SRC" fetch -q "$UPSTREAM"
  git -C "$SRC" checkout -q -f "$BASE_COMMIT"
  git -C "$SRC" clean -q -f -d -x
  git -C "$SRC" apply "$PATCH"
fi
[ -d "$SRC/src" ] || { echo "no source at $SRC" >&2; exit 1; }
tar -C "$SRC" --exclude=./build --exclude='./build*.log' --exclude=./.git --exclude=__pycache__ \
  -czf "$OUT/tcng-src.tar.gz" .

limactl start "$VM" >/dev/null 2>&1 || true
limactl copy "$OUT/tcng-src.tar.gz" "$VM:/tmp/tcng-src.tar.gz"
# shellcheck disable=SC2016
limactl shell "$VM" -- sh -eu -c '
  sudo apk add --no-cache build-base cmake ninja git pkgconf linux-headers patchelf \
    openssl-dev curl-dev flac-dev ffmpeg-dev avahi-dev alsa-lib-dev python3 >/dev/null
  rm -rf /tmp/tcng && mkdir -p /tmp/tcng/tidal-connect-ng && tar -C /tmp/tcng/tidal-connect-ng -xzf /tmp/tcng-src.tar.gz
  cmake -S /tmp/tcng/tidal-connect-ng -B /tmp/tcng/build -G Ninja -DCMAKE_BUILD_TYPE=MinSizeRel >/tmp/tcng/cmake.log
  cmake --build /tmp/tcng/build --parallel "$(getconf _NPROCESSORS_ONLN)" >/tmp/tcng/build.log
  # The VM has no sound card (the virt kernel has no snd-dummy either): the end-to-end app test
  # opens the PortAudio default output, so ALSA gets a null device as its default.
  [ -f /etc/asound.conf ] || printf "pcm.nullout { type null }\npcm.!default { type plug slave.pcm \"nullout\" }\n" |
    sudo tee /etc/asound.conf >/dev/null
  # The upstream Subprocess stdin/EOF test hangs in this VM (posix_spawn + socketpair; untouched
  # by the patch, and the same code resolves every track on the station): left out, with a
  # timeout for the rest so a hang cannot block the build.
  if ! (cd /tmp/tcng/build && ctest --output-on-failure --timeout 120 \
        -E "Subprocess: stdin" >/tmp/tcng/ctest.log 2>&1); then
    tail -40 /tmp/tcng/ctest.log; echo "tests failed: no binary" >&2; exit 1
  fi
  tail -3 /tmp/tcng/ctest.log
  cp /tmp/tcng/build/src/tidal-connect-ng /tmp/tidal-connect-ng
  strip /tmp/tidal-connect-ng
  patchelf --set-interpreter '"$PREFIX"'/lib/ld-musl-aarch64.so.1 --set-rpath "\$ORIGIN/../lib" /tmp/tidal-connect-ng
  patchelf --print-needed /tmp/tidal-connect-ng > /tmp/tidal-connect-ng.needed
'
limactl copy "$VM:/tmp/tidal-connect-ng" "$OUT/tidal-connect-ng"
limactl copy "$VM:/tmp/tidal-connect-ng.needed" "$OUT/tidal-connect-ng.needed"
(cd "$OUT" && shasum -a 256 tidal-connect-ng > tidal-connect-ng.sha256)
echo "built: $OUT/tidal-connect-ng"
cat "$OUT/tidal-connect-ng.needed"
