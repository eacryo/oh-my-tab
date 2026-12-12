#!/bin/bash
# Record the v6 feature demo: clipboard history first (semantic fixture playback over the official
# website in Chrome), then the window-switcher overlay through real keyboard/mouse input. Everything
# scene-specific lives under the output scene directory; the review copy is also copied to out/.
set -euo pipefail
TOOLS="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
ROOT="$(cd "$TOOLS/../.." && pwd)"
scene="${1:-$ROOT/docs/videos/promo/raw/v6-features-$(date +%H%M%S)}"
mkdir -p "$scene"

state_file="$scene/e2e-state.json"
meta="$scene/scene.meta"
visstate="$scene/visibility.tsv"
chrome_profile="/tmp/omt-v6-chrome-$(date +%s)-$$"
log_path="$HOME/Library/Logs/oh-my-tab/oh-my-tab.log"
rm -f "$state_file" "${state_file%.json}.tmp"

recording_started=0
restored=0
config_copy=""
app_pid=""
launch_attempted=0
cleanup() {
  # The demo instance reads this path and may still be running when the script aborts; deleting it
  # would break a later reload (or let a settings write recreate it). Keep it and say where it is.
  if [ -n "$config_copy" ]; then
    if [ -n "$app_pid" ] && kill -0 "$app_pid" 2>/dev/null; then
      echo "[record] config copy kept for pid $app_pid: $config_copy" >&2
    elif [ "$launch_attempted" = "1" ] && [ -z "$app_pid" ]; then
      # A launch was attempted but its pid was never confirmed: keep the copy rather than break a
      # possibly running instance.
      echo "[record] launch attempted, pid unconfirmed; keeping config copy: $config_copy" >&2
    else
      rm -f "$config_copy"
    fi
  fi
  if [ "$recording_started" = "1" ]; then
    "$TOOLS/record_screen.sh" stop "$scene/recording.mov" >/dev/null 2>&1 || true
    recording_started=0
  fi
  if [ "$restored" = "0" ]; then
    "$TOOLS/setup_features.sh" restore "$meta" "$visstate" >/dev/null 2>&1 || true
    restored=1
  fi
}
trap cleanup EXIT

# Set the stage BEFORE launching the demo instance. The demo timeline starts when the app starts;
# doing the slower window setup first keeps the clipboard segment from firing while the scene is
# still being arranged (the first take lost exactly that race).
echo "[record] setting up the current-desktop scene"
"$TOOLS/setup_features.sh" "$meta" "$visstate" "$chrome_profile" | tee "$scene/setup.log"
sleep 0.8

log_offset=0
if [ -f "$log_path" ]; then
  log_offset="$(/usr/bin/stat -f %z "$log_path" 2>/dev/null || echo 0)"
fi

echo "[record] launching dev build with the v6 feature config"
# The app persists config migrations back to the file it loads, so never hand it a tracked asset:
# copy the sample per run and let the disposable copy absorb any rewrite.
config_copy="$(mktemp -t omt-v6-features-config)"
cp "$ROOT/tools/promo-video/assets/v6-features/config.toml" "$config_copy"
launch_attempted=1
if ! restart_out="$(cd "$ROOT" && scripts/dev-restart.sh --no-onboarding \
  --config-file="$config_copy" \
  --demo="$ROOT/tools/promo-video/assets/v6-features/clipboard-demo.toml" \
  --e2e-state="$state_file" 2>&1)"; then
  echo "[record] launch failed" >&2
  exit 1
fi
# Parse the pid before writing the log: if the log write itself fails, the cleanup must already know
# whether an instance may be reading the copy.
app_pid="$(printf '%s\n' "$restart_out" | sed -n 's/^restart ok (app pid \([0-9][0-9]*\).*/\1/p' | head -1)"
printf '%s\n' "$restart_out" >"$scene/restart.log"
echo "$restart_out" | grep -q "^restart ok" || { echo "$restart_out" | tail -12 >&2; exit 1; }
echo "[record] app pid=$app_pid"
rm -f "$state_file" "${state_file%.json}.tmp"

if ! (cd "$ROOT" && scripts/dev-restart.sh --whose-instance) >"$scene/ownership-before.txt" 2>&1; then
  echo "[record] ownership probe failed; refusing to trust the UI" >&2
  cat "$scene/ownership-before.txt" >&2
  exit 1
fi
if ! grep -q '^VERDICT: MINE' "$scene/ownership-before.txt"; then
  echo "[record] running instance is not this worktree's build" >&2
  cat "$scene/ownership-before.txt" >&2
  exit 1
fi

echo "[record] starting screen recording"
"$TOOLS/record_screen.sh" start "$scene/recording.mov" >/dev/null
recording_started=1
sleep 0.5

echo "[record] waiting for the clipboard demo playback to finish"
deadline=$((SECONDS + 45))
playback=""
while [ "$SECONDS" -lt "$deadline" ]; do
  if [ -f "$log_path" ]; then
    tail -c +$((log_offset + 1)) "$log_path" 2>/dev/null >"$scene/demo-log.txt" || true
    if grep -Fq '[demo] playback finished' "$scene/demo-log.txt"; then
      playback="finished"
      break
    fi
    if grep -Eq '\[demo\] playback (failed|cancelled)' "$scene/demo-log.txt"; then
      echo "[record] demo playback did not finish cleanly" >&2
      grep -F '[demo]' "$scene/demo-log.txt" | tail -20 >&2 || true
      exit 1
    fi
  fi
  sleep 0.25
done
if [ "$playback" != "finished" ]; then
  echo "[record] timed out waiting for demo playback" >&2
  grep -F '[demo]' "$scene/demo-log.txt" 2>/dev/null | tail -20 >&2 || true
  exit 1
fi

echo "[record] running the real-input overlay choreography"
sleep 1.0
python3 "$TOOLS/overlay_choreo.py" "$state_file" "$app_pid" | tee "$scene/overlay-choreo.log"

sleep 1.0
"$TOOLS/record_screen.sh" stop "$scene/recording.mov" >/dev/null
recording_started=0

if ! (cd "$ROOT" && scripts/dev-restart.sh --identity-expects="$app_pid") >"$scene/ownership-after.txt" 2>&1; then
  echo "[record] warning: instance identity changed during recording" >&2
  cat "$scene/ownership-after.txt" >&2
fi

out_dir="$ROOT/docs/videos/promo/out"
mkdir -p "$out_dir"
cp "$scene/recording.mov" "$out_dir/$(basename "$scene").mov"
echo "[record] done: $scene/recording.mov"
echo "[record] review copy: $out_dir/$(basename "$scene").mov"

echo "[record] restoring the desktop"
"$TOOLS/setup_features.sh" restore "$meta" "$visstate" | tee "$scene/restore.log"
restored=1

echo "[record] restoring the normal dev instance"
if (cd "$ROOT" && scripts/dev-restart.sh --no-onboarding) >"$scene/restart-normal.log" 2>&1; then
  grep -E '^(restart ok|build-version:)' "$scene/restart-normal.log" || true
else
  echo "[record] warning: normal dev instance restore failed; see $scene/restart-normal.log" >&2
fi
