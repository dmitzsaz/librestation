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
  { s = s $0 "\n" }
  END {
    p = ENVIRON["P"]; gsub(/\\/, "\\\\", p); gsub(/"/, "\\\"", p)
    i = index(s, "{"); if (!i) exit 1
    rest = substr(s, i + 1)
    printf "%s \"proxy\": \"%s\"%s%s", substr(s, 1, i), p, (rest ~ /^[ \t\r\n]*[}]/ ? "" : ","), rest
  }
' "$CFG" > "$CFG.new" && chmod 600 "$CFG.new" && mv -f "$CFG.new" "$CFG" || {
  rm -f "$CFG.new"
  echo "llmd: cannot add the proxy to $CFG" >&2
  exit 1
}
echo "llmd: proxy taken from tidal.conf"
