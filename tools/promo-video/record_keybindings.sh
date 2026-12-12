#!/bin/bash
# Record the v6 key-bindings demo on the current desktop. The scene has exactly one clean Chrome
# window; the bindings under test then open System Settings and Finder themselves. Everything
# scene-specific lives under the output scene directory; the review copy is also copied to out/.
set -euo pipefail
TOOLS="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
ROOT="$(cd "$TOOLS/../.." && pwd)"
scene="${1:-$ROOT/docs/videos/promo/raw/v6-keybindings-$(date +%H%M%S)}"
mkdir -p "$scene"

meta="$scene/scene.meta"
visstate="$scene/visibility.tsv"
finder_before="$scene/finder-before.txt"
chrome_profile="/tmp/omt-v6-keybind-chrome-$(date +%s)-$$"
log_path="$HOME/Library/Logs/oh-my-tab/oh-my-tab.log"
backdrop_bin="$scene/desktop-backdrop"
backdrop_pid=0
finder_prefs_changed=0
finder_target_exists_file="$scene/finder-NewWindowTarget.exists"
finder_target_value_file="$scene/finder-NewWindowTarget.value"
finder_path_exists_file="$scene/finder-NewWindowTargetPath.exists"
finder_path_value_file="$scene/finder-NewWindowTargetPath.value"

restore_finder_prefs() {
  [ "$finder_prefs_changed" = "1" ] || return 0
  if [ "$(cat "$finder_target_exists_file" 2>/dev/null || echo 0)" = "1" ]; then
    defaults write com.apple.finder NewWindowTarget -string "$(cat "$finder_target_value_file")" >/dev/null 2>&1 || true
  else
    defaults delete com.apple.finder NewWindowTarget >/dev/null 2>&1 || true
  fi
  if [ "$(cat "$finder_path_exists_file" 2>/dev/null || echo 0)" = "1" ]; then
    defaults write com.apple.finder NewWindowTargetPath -string "$(cat "$finder_path_value_file")" >/dev/null 2>&1 || true
  else
    defaults delete com.apple.finder NewWindowTargetPath >/dev/null 2>&1 || true
  fi
  finder_prefs_changed=0
  # Finder only reads these keys on launch. Restarting it is already part of this repository's dev
  # restart path, and doing it here too is what makes even an aborted take restore the real pref.
  killall Finder >/dev/null 2>&1 || true
}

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
  restore_finder_prefs
  if [ "$backdrop_pid" != "0" ]; then
    kill "$backdrop_pid" >/dev/null 2>&1 || true
    backdrop_pid=0
  fi
  if [ "$recording_started" = "1" ]; then
    "$TOOLS/record_screen.sh" stop "$scene/recording.mov" >/dev/null 2>&1 || true
    recording_started=0
  fi
  if [ "$restored" = "0" ]; then
    # setup_keybindings.sh writes the same visibility format as setup_features.sh; reuse the
    # battle-tested restore half instead of maintaining a second copy.
    "$TOOLS/setup_features.sh" restore "$meta" "$visstate" >/dev/null 2>&1 || true
    restored=1
  fi
}
trap cleanup EXIT

# Finder windows created by quick.open_finder are not part of the visibility snapshot's minimized
# state in any useful way, so close exactly the windows whose ids did not exist before the take.
echo "[record] snapshotting pre-existing Finder windows"
osascript >"$finder_before" 2>/dev/null <<'ASEOF' || true
tell application "Finder"
	set out to ""
	try
		repeat with i from 1 to count of windows
			set out to out & "|" & (id of window i as text) & "|" & linefeed
		end repeat
	end try
	return out
end tell
ASEOF

# Snapshot Finder's new-window target preference. The take temporarily points it at a clean fixture
# folder so the very first frame of the new window is already sanitized; restoring by hand after the
# window has appeared is not enough, because even one frame of the real home directory is leakage.
if defaults read com.apple.finder NewWindowTarget >"$finder_target_value_file" 2>/dev/null; then
  echo 1 >"$finder_target_exists_file"
else
  echo 0 >"$finder_target_exists_file"
  : >"$finder_target_value_file"
fi
if defaults read com.apple.finder NewWindowTargetPath >"$finder_path_value_file" 2>/dev/null; then
  echo 1 >"$finder_path_exists_file"
else
  echo 0 >"$finder_path_exists_file"
  : >"$finder_path_value_file"
fi

close_extra_finder_windows() {
  # Finder window ids are not stable enough to use as a cleanup identity across minimize/restore
  # cycles. The only safe identity is the staging target itself: close windows showing exactly the
  # throwaway demo folder, never anything merely absent from the pre-take id list.
  local demo_real
  demo_real="$(python3 -c 'import os,sys; print(os.path.realpath(sys.argv[1]))' "$chrome_profile/finder-demo")"
  osascript - "$demo_real" >/dev/null 2>&1 <<'ASEOF' || true
on run argv
	set wanted to item 1 of argv
	tell application "Finder"
		repeat with i from 1 to count of windows
			try
				set targetPath to POSIX path of (target of window i as alias)
				if targetPath is wanted or targetPath is wanted & "/" then close window i
			end try
		end repeat
	end tell
end run
ASEOF
}

echo "[record] setting up the key-bindings scene"
"$TOOLS/setup_keybindings.sh" "$meta" "$visstate" "$chrome_profile" | tee "$scene/setup.log"
sleep 0.8

echo "[record] pointing new Finder windows at the clean demo folder"
finder_url="$(python3 - "$chrome_profile/finder-demo" <<'PY'
import os
import sys
import urllib.parse
path = os.path.realpath(sys.argv[1])
print("file://" + urllib.parse.quote(path) + "/")
PY
)"
defaults write com.apple.finder NewWindowTarget -string "PfLo"
defaults write com.apple.finder NewWindowTargetPath -string "$finder_url"
finder_prefs_changed=1

echo "[record] starting the neutral desktop backdrop"
swiftc -O "$TOOLS/desktop_backdrop.swift" -o "$backdrop_bin"
"$backdrop_bin" 75 >/dev/null 2>&1 &
backdrop_pid=$!
sleep 0.5

log_offset=0
log_inode=""
if [ -f "$log_path" ]; then
  log_offset="$(/usr/bin/stat -f %z "$log_path" 2>/dev/null || echo 0)"
  log_inode="$(/usr/bin/stat -f %i "$log_path" 2>/dev/null || true)"
fi

echo "[record] launching dev build with the v6 key-binding config"
# The app persists config migrations back to the file it loads, so never hand it a tracked asset:
# copy the sample per run and let the disposable copy absorb any rewrite.
config_copy="$(mktemp -t omt-v6-keybind-config)"
cp "$ROOT/tools/promo-video/assets/v6-features/config.toml" "$config_copy"
launch_attempted=1
if ! restart_out="$(cd "$ROOT" && scripts/dev-restart.sh --no-onboarding \
  --config-file="$config_copy" 2>&1)"; then
  echo "[record] launch failed" >&2
  exit 1
fi
# Parse the pid before writing the log: if the log write itself fails, the cleanup must already know
# whether an instance may be reading the copy.
app_pid="$(printf '%s\n' "$restart_out" | sed -n 's/^restart ok (app pid \([0-9][0-9]*\).*/\1/p' | head -1)"
printf '%s\n' "$restart_out" >"$scene/restart.log"
echo "$restart_out" | grep -q "^restart ok" || { echo "$restart_out" | tail -12 >&2; exit 1; }
echo "[record] app pid=$app_pid"
if ! grep -q 'Finder restarted' "$scene/restart.log"; then
  # Normally dev-restart has already restarted Finder for the extension. If a future change makes
  # that unnecessary, Finder still has to relaunch once here so it reads the temporary target pref.
  killall Finder >/dev/null 2>&1 || true
  sleep 0.8
fi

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

echo "[record] running the real-input key-binding choreography"
python3 "$TOOLS/keybindings_choreo.py" "$finder_before" "$chrome_profile/finder-demo" | tee "$scene/keybindings-choreo.log"

sleep 0.8
"$TOOLS/record_screen.sh" stop "$scene/recording.mov" >/dev/null
recording_started=0
kill "$backdrop_pid" >/dev/null 2>&1 || true
backdrop_pid=0

if ! (cd "$ROOT" && scripts/dev-restart.sh --identity-expects="$app_pid") >"$scene/ownership-after.txt" 2>&1; then
  echo "[record] warning: instance identity changed during recording" >&2
  cat "$scene/ownership-after.txt" >&2
fi

# Verify that every demonstrated binding actually fired. This is stronger than trusting the
# injected events: a missed accessibility/IME edge case fails the take instead of producing a video
# with a silently absent action.
# The app log can rotate during a take. Follow the original inode into .1 when that happens;
# concatenating rotated files blindly would let stale key lines from earlier takes mask a miss.
: >"$scene/keybind-log.txt"
current_log_inode="$(/usr/bin/stat -f %i "$log_path" 2>/dev/null || true)"
if [ -n "$log_inode" ] && [ -n "$current_log_inode" ] && [ "$current_log_inode" = "$log_inode" ]; then
  tail -c +$((log_offset + 1)) "$log_path" 2>/dev/null >"$scene/keybind-log.txt" || true
elif [ -n "$log_inode" ] && [ -f "$log_path.1" ] && [ "$(/usr/bin/stat -f %i "$log_path.1" 2>/dev/null || true)" = "$log_inode" ]; then
  tail -c +$((log_offset + 1)) "$log_path.1" 2>/dev/null >"$scene/keybind-log.txt" || true
  cat "$log_path" 2>/dev/null >>"$scene/keybind-log.txt" || true
else
  cat "$log_path" 2>/dev/null >"$scene/keybind-log.txt" || true
fi
require_count() {
  local pattern="$1" minimum="$2" actual
  actual="$(grep -F "$pattern" "$scene/keybind-log.txt" 2>/dev/null | wc -l | tr -d ' ')"
  if [ "$actual" -lt "$minimum" ]; then
    echo "[record] expected at least $minimum log line(s) for '$pattern', found $actual" >&2
    exit 1
  fi
}
require_count '[keybind] pressed window.snap_up' 2
require_count '[keybind] pressed window.snap_down' 1
require_count '[keybind] pressed window.snap_left' 1
require_count '[keybind] pressed window.snap_right' 1
require_count '[keybind] pressed quick.open_settings' 1
require_count '[keybind] pressed quick.open_finder' 1
require_count '[keybind] pressed quick.show_desktop' 2
require_count '[keybind] gesture quick.locate_pointer' 1
echo "[record] all demonstrated bindings fired"

out_dir="$ROOT/docs/videos/promo/out"
mkdir -p "$out_dir"
review_copy="$out_dir/$(basename "$scene").mov"
subtitled_copy="$out_dir/$(basename "$scene")-subtitled.mp4"
cp "$scene/recording.mov" "$review_copy"
python3 "$TOOLS/burn_keybindings_subtitles.py" "$review_copy" "$subtitled_copy" >/dev/null
echo "[record] done: $scene/recording.mov"
echo "[record] review copy: $review_copy"
echo "[record] subtitled copy: $subtitled_copy"

echo "[record] cleaning demo-created Finder/System Settings state"
close_extra_finder_windows
restore_finder_prefs
if ! awk -F '\t' '$3 == "System Settings" { found=1 } END { exit found ? 0 : 1 }' "$visstate" 2>/dev/null; then
  osascript -e 'tell application "System Settings" to quit' >/dev/null 2>&1 || true
fi

echo "[record] restoring the desktop"
"$TOOLS/setup_features.sh" restore "$meta" "$visstate" | tee "$scene/restore.log"
restored=1

echo "[record] restoring the normal dev instance"
if (cd "$ROOT" && scripts/dev-restart.sh --no-onboarding) >"$scene/restart-normal.log" 2>&1; then
  grep -E '^(restart ok|build-version:)' "$scene/restart-normal.log" || true
else
  echo "[record] warning: normal dev instance restore failed; see $scene/restart-normal.log" >&2
fi
