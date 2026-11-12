#!/bin/sh
# Gives llmd the SOCKS5 proxy TIDAL already uses (OpenAI refuses Russian addresses). Reads it
# on the station from tidal.conf, so the credentials never leave the device. Run by install.sh
# after llmd.json is uploaded; does nothing when llmd.json already sets "proxy" or TIDAL has none.
CFG=/data/librestation/etc/llmd.json
TC=/data/local/opt/tidal-connect/etc/tidal.conf
[ -f "$CFG" ] && [ -f "$TC" ] || exit 0
grep -q '"proxy"' "$CFG" && exit 0
P=$(sed -n "s/^SOCKS5_PROXY=[\"']\{0,1\}\([^\"']*\).*/\1/p" "$TC" | tail -n 1)
[ -n "$P" ] || exit 0
P=$P awk '
  BEGIN { p = ENVIRON["P"]; gsub(/\\/, "\\\\", p); gsub(/"/, "\\\"", p) }
  !done { i = index($0, "{"); if (i) { $0 = substr($0, 1, i) " \"proxy\": \"" p "\"," substr($0, i + 1); done = 1 } }
  { print }
' "$CFG" > "$CFG.new" && chmod 600 "$CFG.new" && mv -f "$CFG.new" "$CFG"
echo "llmd: proxy taken from tidal.conf"
