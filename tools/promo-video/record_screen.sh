#!/bin/bash
set -euo pipefail

usage() {
  echo "usage: $0 <start|stop|status> <output.mov>" >&2
  exit 2
}

[ "$#" -eq 2 ] || usage
cmd="$1"
out="$2"
pidfile="${out}.pid"
logfile="${out}.log"

case "$cmd" in
  start)
    mkdir -p "$(dirname "$out")"
    rm -f "$out" "$pidfile" "$logfile"
    screencapture -x -C -v "$out" >"$logfile" 2>&1 &
    pid=$!
    echo "$pid" >"$pidfile"
    sleep 0.35
    if ! kill -0 "$pid" 2>/dev/null; then
      echo "record_screen: screencapture exited at startup" >&2
      cat "$logfile" >&2 || true
      exit 1
    fi
    echo "recording pid=$pid out=$out"
    ;;
  stop)
    [ -f "$pidfile" ] || { echo "record_screen: no pid file for $out" >&2; exit 1; }
    pid="$(cat "$pidfile")"
    if kill -0 "$pid" 2>/dev/null; then
      kill -INT "$pid" 2>/dev/null || true
      for _ in 1 2 3 4 5 6 7 8 9 10 11 12 13 14 15 16 17 18 19 20; do
        kill -0 "$pid" 2>/dev/null || break
        sleep 0.15
      done
    fi
    rm -f "$pidfile"
    if [ ! -s "$out" ]; then
      echo "record_screen: missing or empty output $out" >&2
      cat "$logfile" >&2 || true
      exit 1
    fi
    ffprobe -v error -select_streams v:0 -show_entries stream=codec_name,width,height,r_frame_rate -of csv=p=0 "$out" | sed "s|^|stopped $out |"
    ;;
  status)
    if [ -f "$pidfile" ] && kill -0 "$(cat "$pidfile")" 2>/dev/null; then
      echo "recording pid=$(cat "$pidfile") out=$out"
    else
      echo "not recording $out"
    fi
    ;;
  *) usage ;;
esac
