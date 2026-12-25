#!/bin/sh
# Usage: build.sh WORKING_DIRECTORY  (see ROOM.md for inputs)
set -eu
out=$(cd "$1" && pwd)
cd "$(dirname "$0")"
for abi in musl gnu; do
    target=aarch64-linux-musl
    if [ "$abi" = gnu ]; then target=aarch64-linux-gnu.2.36; fi
    zig cc -target "$target" -I"$out/alsa-lib-1.2.14/include" -DPIC -fPIC -shared -O2 -Wall -Wextra -Werror -s pcm.c "$out/asound-$abi.so" -o "$out/music-$abi.so"
    zig cc -target "$target" -I"$out/alsa-lib-1.2.14/include" -dynamic -O2 -Wall -Wextra -Werror -s probe.c "$out/asound-$abi.so" -o "$out/probe-$abi"
done
# TIDAL and Shairport use musl, Auvren the system's glibc.
sed 's/music-musl\.so/music-gnu.so/' players.conf >"$out/auvren.conf"
