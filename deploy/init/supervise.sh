#!/bin/sh
# Keeps one daemon running with back-off; logs to /data/librestation/log/<name>.log, rotated to
# <name>.log.1 whenever it passes 1 MiB — also while the daemon keeps running, so a daemon
# stuck logging errors cannot fill /data.
# Usage: supervise.sh <name> <command> [args...]   (BusyBox ash)
#        supervise.sh --stop <pidfile>
#
# Started by `start-stop-daemon -b -m`: BusyBox setsid()s and forks once more, so the pidfile
# holds a child of the new session's leader — not the group leader itself. The supervisor,
# the daemon, its helpers (amixer, …) and the log pipeline all share that process group, and
# nothing else does (the session is new). --stop signals the whole group (TERM, then KILL
# after 3 s), so nothing is orphaned and nothing respawns.
if [ "$1" = "--stop" ]; then
  PIDF=$2
  pid=$(cat "$PIDF" 2>/dev/null)
  [ -n "$pid" ] && [ -d "/proc/$pid" ] || { rm -f "$PIDF"; exit 0; }
  # Fields 5/6 of /proc/<pid>/stat: process group, session (the name in field 2 has no spaces).
  pgid=$(cut -d' ' -f5 "/proc/$pid/stat" 2>/dev/null)
  sid=$(cut -d' ' -f6 "/proc/$pid/stat" 2>/dev/null)
  mysid=$(cut -d' ' -f6 /proc/$$/stat 2>/dev/null)
  # Only a group of its own session (never ours, never init's).
  if [ -n "$pgid" ] && [ "$pgid" -gt 1 ] && [ "$sid" = "$pgid" ] && [ "$sid" != "$mysid" ]; then
    target="-$pgid"
  else
    target="$pid"
  fi
  kill -TERM "$target" 2>/dev/null
  i=0
  while kill -0 "$target" 2>/dev/null && [ $i -lt 30 ]; do usleep 100000; i=$((i + 1)); done
  kill -KILL "$target" 2>/dev/null
  rm -f "$PIDF"
  exit 0
fi
NAME=$1; shift
# Advertise software ducking only for receivers routed through the PCM socket.
ROOM=/data/librestation/room
if [ "$NAME" = auvren-adapter ] && [ -s "$ROOM/auvren.conf" ]; then
  export ALSA_CONFIG_PATH="$ROOM/auvren.conf"
  set -- "$@" --shared-output
elif [ "$NAME" = tidal-adapter ] && [ -s "$ROOM/players.conf" ] &&
     cmp -s "$ROOM/players.conf" /data/local/opt/tidal-connect/etc/asound.conf; then
  set -- "$@" --shared-output
fi
DIR=/data/librestation/log
LOG=$DIR/$NAME.log
MAX=1048576
CODE=/run/librestation/$NAME.exit
mkdir -p "$DIR" /run/librestation

# stdin → $LOG, rotating by size.
logcap() {
  n=0
  [ -f "$LOG" ] && n=$(wc -c < "$LOG")
  while IFS= read -r line; do
    printf '%s\n' "$line" >>"$LOG"
    n=$((n + ${#line} + 1))
    if [ "$n" -gt "$MAX" ]; then
      mv -f "$LOG" "$LOG.1"
      n=0
    fi
  done
}

delay=1
while :; do
  start=$(date +%s)
  # The pipeline's status is the logger's: the daemon's exit code goes through a file.
  { "$@" 2>&1; echo $? >"$CODE"; } | logcap
  code=$(cat "$CODE" 2>/dev/null || echo "?")
  echo "$(date) $NAME exited with $code" | logcap
  [ $(( $(date +%s) - start )) -gt 60 ] && delay=1
  sleep $delay
  [ $delay -lt 30 ] && delay=$((delay * 2))
done
