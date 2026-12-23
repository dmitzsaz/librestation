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
cp players.conf "$out/players.conf"
sed 's/music-musl\.so/music-gnu.so/' players.conf >"$out/auvren.conf"
sed 's/output_rate = 48000;/output_rate = "auto";/
     s/output_format = "S16_LE";/output_format = ("S32_LE", "S24_3LE", "S16_LE");/' \
    ../../airplay/shairport-sync.conf >"$out/shairport-sync.conf"
grep -q 'output_rate = "auto"' "$out/shairport-sync.conf"
grep -q 'output_format = ("S32_LE"' "$out/shairport-sync.conf"
