#!/bin/bash
# Set up the v6 feature-demo scene on the CURRENT desktop. The browser is a throwaway Chrome
# profile, so the user's own Chrome windows are never closed or rearranged; Ghostty is likewise a
# separate instance started for the take. Usage:
#   setup_features.sh <meta-file> <visibility-state-file> <chrome-profile-dir>
#   setup_features.sh restore <meta-file> <visibility-state-file>
set -euo pipefail

mode="${1:-setup}"
if [ "$mode" = "restore" ]; then
  meta="${2:?meta file required}"
  visstate="${3:?visibility state file required}"

  if [ -f "$meta" ]; then
    # shellcheck disable=SC1090
    . "$meta"
    if [ -n "${chrome_pid:-}" ] && kill -0 "$chrome_pid" 2>/dev/null; then
      if ps -p "$chrome_pid" -o command= 2>/dev/null | grep -F -- "--user-data-dir=${chrome_profile:-/definitely/not/ours}" >/dev/null; then
        kill "$chrome_pid" 2>/dev/null || true
      fi
    fi
    if [ -n "${ghostty_pid:-}" ] && kill -0 "$ghostty_pid" 2>/dev/null; then
      if [ "$(ps -p "$ghostty_pid" -o command= 2>/dev/null | awk '{print $1}')" = "/Applications/Ghostty.app/Contents/MacOS/ghostty" ]; then
        kill "$ghostty_pid" 2>/dev/null || true
      fi
    fi
  fi

  # Restore the pre-take visibility state process by process. PIDs that exited in the meantime are
  # simply absent; visibility is a per-process launch-services property, not a window mutation.
  if [ -f "$visstate" ]; then
    while IFS=$'\t' read -r pid was_visible _app_name _window_index _was_minimized; do
      [ -n "$pid" ] || continue
      osascript - "$pid" "$was_visible" >/dev/null 2>&1 <<'ASEOF' || true
on run argv
	set thePid to (item 1 of argv) as integer
	set wantVisible to ((item 2 of argv) is "true")
	tell application "System Events"
		try
			set p to missing value
			repeat with candidateProcess in (every process)
				try
					if (unix id of candidateProcess) is thePid then set p to candidateProcess
				end try
			end repeat
			set visible of p to wantVisible
		end try
	end tell
end run
ASEOF
    done <"$visstate"

    # Unminimize exactly the windows that were unminimized before the take. Windows already in the
    # Dock stay there; window indexes are stable during the take because the user is not interacting
    # with those applications while the recording runs.
    while IFS=$'\t' read -r pid _was_visible _app_name window_index was_minimized; do
      [ -n "$pid" ] || continue
      [ "$window_index" != "0" ] || continue
      [ "$was_minimized" = "false" ] || continue
      osascript - "$pid" "$window_index" >/dev/null 2>&1 <<'ASEOF' || true
on run argv
	set thePid to (item 1 of argv) as integer
	set theIndex to (item 2 of argv) as integer
	tell application "System Events"
		try
			set p to missing value
			repeat with candidateProcess in (every process)
				try
					if (unix id of candidateProcess) is thePid then set p to candidateProcess
				end try
			end repeat
			if (count of windows of p) >= theIndex then
				set value of attribute "AXMinimized" of window theIndex of p to false
			end if
		end try
	end tell
end run
ASEOF
    done <"$visstate"
  fi

  # If System Settings was not visible before the take, do not leave it visible just because the
  # scene opened it. If it WAS visible, the per-pid restoration above has already restored that.
  if [ -f "$visstate" ] && ! awk -F '\t' '$3 == "System Settings" && $2 == "true" {found=1} END {exit !found}' "$visstate"; then
    osascript >/dev/null 2>&1 <<'ASEOF' || true
tell application "System Events"
	try
		set visible of process "System Settings" to false
	end try
end tell
ASEOF
  fi
  echo "[setup] restored"
  exit 0
fi

meta="${1:?meta file required}"
visstate="${2:?visibility state file required}"
chrome_profile="${3:?chrome profile dir required}"
rm -f "$meta" "$visstate"

# 1. Snapshot visibility before touching anything, then hide every visible GUI app. Hidden windows
#    are not switcher candidates in the recording config, and hiding also cleans the picture itself.
osascript >"$visstate" <<'ASEOF'
tell application "System Events"
	set out to ""
	repeat with p in (every process whose background only is false)
		try
			set pidText to (unix id of p) as text
			set visText to (visible of p) as text
			set appName to name of p
			set windowCount to count of windows of p
			if windowCount is 0 then
				set out to out & pidText & tab & visText & tab & appName & tab & "0" & tab & "" & linefeed
			else
				repeat with i from 1 to windowCount
					set minText to "unknown"
					try
						set minText to (value of attribute "AXMinimized" of window i of p) as text
					end try
					set out to out & pidText & tab & visText & tab & appName & tab & i & tab & minText & linefeed
				end repeat
			end if
		end try
	end repeat
	return out
end tell
ASEOF

# Minimize every pre-existing window before hiding applications. Hiding alone is not reliable for
# every process on this machine (Finder, Notes, Clash and the user's normal Chrome all leaked into
# the first take); minimized windows are both out of the picture and excluded by the recording
# config. The state table above lets restore touch only the windows that were not already minimized.
osascript >/dev/null 2>&1 <<'ASEOF' || true
tell application "System Events"
	repeat with p in (every process whose background only is false)
		repeat with w in (every window of p)
			try
				set value of attribute "AXMinimized" of w to true
			end try
		end repeat
	end repeat
end tell
ASEOF
sleep 0.5

osascript >/dev/null 2>&1 <<'ASEOF' || true
tell application "System Events"
	repeat with p in (every process whose background only is false)
		try
			set visible of p to false
		end try
	end repeat
end tell
ASEOF
sleep 0.7

# 2. Open System Settings and the separate clean Ghostty instance FIRST. Their activation is
#    asynchronous; Chrome is launched only after them so no later application launch can steal the
#    official-site backdrop away again.
open "x-apple.systempreferences:com.apple.Appearance-Settings.extension" >/dev/null 2>&1 || open -a "System Settings" >/dev/null 2>&1 || true
sleep 0.9
before_ghostty=" $(pgrep -f '^/Applications/Ghostty\.app/Contents/MacOS/ghostty' 2>/dev/null | tr '\n' ' ' || true) "
open -na Ghostty --args -e /bin/zsh >/dev/null 2>&1 || true
ghostty_pid=""
for _ in 1 2 3 4 5 6 7 8 9 10 11 12 13 14 15; do
  while IFS= read -r pid; do
    [ -n "$pid" ] || continue
    case "$before_ghostty" in
      *" $pid "*) ;;
      *) ghostty_pid="$pid" ;;
    esac
  done < <(pgrep -f '^/Applications/Ghostty\.app/Contents/MacOS/ghostty' 2>/dev/null || true)
  [ -n "$ghostty_pid" ] && break
  sleep 0.2
done
sleep 1.4

# 3. Open a throwaway Chrome profile with three demo windows. Opening each URL with --new-window in
#    the same profile keeps them inside one demo browser instance, while the unique user-data-dir
#    keeps the user's own Chrome instance and windows completely out of the scene. Translate and
#    session-restore UI are disabled both by preference and by command-line switch: either one alone
#    left a foreground bubble window in earlier takes.
mkdir -p "$chrome_profile/Default"
cat >"$chrome_profile/Default/Preferences" <<'EOF'
{"translate":{"enabled":false},"browser":{"check_default_browser":false},"session":{"restore_on_startup":4}}
EOF
chrome_bin="/Applications/Google Chrome.app/Contents/MacOS/Google Chrome"
chrome_args=(
  "--user-data-dir=$chrome_profile"
  --allow-browser-signin=false
  --disable-sync
  --no-first-run
  --no-default-browser-check
  --disable-session-crashed-bubble
  --hide-crash-restore-bubble
  --disable-translate
  --disable-features=Translate,TranslateUI
)
# Launch the executable directly. `open -na` is not sufficient here: when the user's normal Chrome
# is already running, LaunchServices can forward the request to that existing instance and the new
# windows then inherit the user's profile, extensions and avatar. Direct execution is what makes the
# unique user-data-dir a real separate Chrome instance. `--guest` is deliberately NOT used: when
# the user's normal Chrome is already running, guest mode was observed to hand the windows back to
# that ordinary profile, bringing extensions and the signed-in avatar into the take.
"$chrome_bin" "${chrome_args[@]}" --new-window "https://github.com/eacryo/oh-my-tab" >/dev/null 2>&1 &
chrome_pid=$!
for _ in 1 2 3 4 5 6 7 8 9 10 11 12 13 14 15 16 17 18 19 20; do
  if kill -0 "$chrome_pid" 2>/dev/null && ps -p "$chrome_pid" -o command= 2>/dev/null | grep -F -- "--user-data-dir=$chrome_profile" >/dev/null; then
    break
  fi
  sleep 0.2
done
if ! kill -0 "$chrome_pid" 2>/dev/null || ! ps -p "$chrome_pid" -o command= 2>/dev/null | grep -F -- "--user-data-dir=$chrome_profile" >/dev/null; then
  echo "[setup] could not identify the throwaway Chrome process" >&2
  exit 1
fi
sleep 1.2
# Later invocations with the same user-data-dir hand the URL to the already-running demo instance
# and exit; they do not touch the user's ordinary Chrome because the profile lock selects the demo
# instance as their singleton target.
"$chrome_bin" "${chrome_args[@]}" --new-window "https://example.com" >/dev/null 2>&1 &
sleep 1.2
# The official-site window is opened LAST inside Chrome, so it is already the browser's front
# window before the final activation below.
"$chrome_bin" "${chrome_args[@]}" --new-window "https://oh-my-tab.app/zh/" >/dev/null 2>&1 &
sleep 2.2

cat >"$meta" <<EOF
chrome_pid=$chrome_pid
ghostty_pid=$ghostty_pid
chrome_profile=$chrome_profile
EOF

# 4. Maximize exactly the demo windows. Never enumerate Chrome by name alone: the user's ordinary
#    Chrome instance has the same process name and must not be moved.
export DEMO_CHROME_PID="$chrome_pid"
export DEMO_GHOSTTY_PID="$ghostty_pid"
osascript >/dev/null 2>&1 <<'ASEOF' || true
tell application "Finder"
	set desktopBounds to bounds of window of desktop
end tell
set sx to item 1 of desktopBounds
set sy to item 2 of desktopBounds
set sw to (item 3 of desktopBounds) - sx
set sh to (item 4 of desktopBounds) - sy
set chromePid to (system attribute "DEMO_CHROME_PID") as integer
set ghosttyPid to 0
try
	set ghosttyPid to (system attribute "DEMO_GHOSTTY_PID") as integer
end try
tell application "System Events"
	repeat with p in (every process whose background only is false)
		set pid to unix id of p
		if pid is chromePid or pid is ghosttyPid or name of p is "System Settings" then
			repeat with w in (every window of p)
				try
					set position of w to {sx, sy}
					set size of w to {sw, sh}
				end try
			end repeat
		end if
	end repeat
end tell
ASEOF

# Dismiss Chrome's first-run sign-in bubble. The click is deliberately in the left page margin of
# the maximized official-site window: it activates the demo window and closes the bubble without
# touching page content. This happens before recording starts.
script_dir="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
python3 "$script_dir/click_point.py" 30 500 >/dev/null 2>&1 || true
sleep 0.5

# 5. Activation is asynchronous on this machine. Reassert it in a retry loop and require two
#    consecutive positive reads, so a still-launching Settings/Ghostty instance cannot steal focus
#    immediately after a single lucky probe.
frontmost_ok=0
positive_reads=0
for _ in 1 2 3 4 5 6 7 8 9 10 11 12 13 14 15 16 17 18 19 20 21 22 23 24 25 26 27 28 29 30 31 32; do
  answer="$(osascript 2>/dev/null <<'ASEOF' || true
tell application "System Events"
	try
		set chromePid to (system attribute "DEMO_CHROME_PID") as integer
		set p to missing value
		repeat with candidateProcess in (every process)
			try
				if (unix id of candidateProcess) is chromePid then set p to candidateProcess
			end try
		end repeat
		set frontmost of p to true
		repeat with w in (every window of p)
			try
				if name of w contains "Oh My Tab" then perform action "AXRaise" of w
			end try
		end repeat
		if frontmost of p then
			set frontWindow to name of window 1 of p
			if frontWindow contains "Oh My Tab" then return "yes"
		end if
	end try
	return "no"
end tell
ASEOF
)"
  if [ "$answer" = "yes" ]; then
    positive_reads=$((positive_reads + 1))
    if [ "$positive_reads" -ge 2 ]; then
      frontmost_ok=1
      break
    fi
  else
    positive_reads=0
  fi
  sleep 0.35
done
if [ "$frontmost_ok" != "1" ]; then
  echo "[setup] official-site Chrome window did not become stably frontmost" >&2
  exit 1
fi

echo "[setup] feature scene ready chrome_pid=$chrome_pid ghostty_pid=${ghostty_pid:-none}"
