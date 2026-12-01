#!/bin/bash
# Set up the key-bindings demo scene on the CURRENT desktop. Only one clean Chrome window is opened;
# System Settings and Finder intentionally stay closed because the demo bindings themselves open them.
# The visibility-state format is shared with setup_features.sh, whose restore mode is reused by the
# recording driver.
set -euo pipefail

meta="${1:?meta file required}"
visstate="${2:?visibility state file required}"
chrome_profile="${3:?chrome profile dir required}"
rm -f "$meta" "$visstate"

# 1. Snapshot visibility and per-window minimized state before touching anything.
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

# 2. Minimize what can be minimized, then hide every visible GUI app. Some apps (notably Chrome)
# ignore AXMinimized writes, which is why hiding is still needed; hidden apps are both out of the
# picture and excluded by the demo config.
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

# Finder and System Settings are opened by the quick actions under test. Keep those two processes
# unhidden even though their pre-existing windows were minimized above: opening a window inside a
# still-hidden process can leave the new window invisible until an unrelated activation happens.
osascript >/dev/null 2>&1 <<'ASEOF' || true
tell application "System Events"
	repeat with processName in {"Finder", "System Settings"}
		try
			if exists process processName then set visible of process processName to true
		end try
	end repeat
end tell
ASEOF
sleep 0.3

# 3. Open one throwaway-profile Chrome window. Direct executable launch is required: `open -na` can
#    hand the request to the user's normal Chrome instance, profile and all.
mkdir -p "$chrome_profile/Default"
cat >"$chrome_profile/Default/Preferences" <<'EOF'
{"translate":{"enabled":false},"browser":{"check_default_browser":false},"session":{"restore_on_startup":4}}
EOF

# quick.open_finder necessarily opens a real Finder window. Give the choreography a clean folder to
# steer that new window to, so the user's own home-directory filenames never become part of the promo.
finder_demo="$chrome_profile/finder-demo"
mkdir -p "$finder_demo/Documents" "$finder_demo/Pictures" "$finder_demo/Projects"
printf 'Welcome to Oh My Tab\n' >"$finder_demo/README.txt"
printf 'Product notes\n' >"$finder_demo/Documents/Notes.txt"
printf 'Launch checklist\n' >"$finder_demo/Projects/Roadmap.txt"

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
"$chrome_bin" "${chrome_args[@]}" --new-window "https://oh-my-tab.app/zh/" >/dev/null 2>&1 &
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
sleep 2.2

cat >"$meta" <<EOF
chrome_pid=$chrome_pid
ghostty_pid=
chrome_profile=$chrome_profile
EOF

# 4. Put the window in a clearly normal, centered state. The snap demo then shows a real sequence:
#    maximize -> bottom half -> minimize -> restore/maximize -> left half -> right half.
export DEMO_CHROME_PID="$chrome_pid"
osascript >/dev/null 2>&1 <<'ASEOF' || true
tell application "Finder"
	set desktopBounds to bounds of window of desktop
end tell
set sx to item 1 of desktopBounds
set sy to item 2 of desktopBounds
set sw to (item 3 of desktopBounds) - sx
set sh to (item 4 of desktopBounds) - sy
set winW to round (sw * 0.66)
set winH to round (sh * 0.72)
set winX to sx + round ((sw - winW) / 2)
set winY to sy + round ((sh - winH) / 2) + 36
set chromePid to (system attribute "DEMO_CHROME_PID") as integer
tell application "System Events"
	set p to missing value
	repeat with candidateProcess in (every process)
		try
			if (unix id of candidateProcess) is chromePid then set p to candidateProcess
		end try
	end repeat
	if p is not missing value then
		repeat with w in (every window of p)
			try
				set position of w to {winX, winY}
				set size of w to {winW, winH}
			end try
		end repeat
	end if
end tell
ASEOF
sleep 0.5

# 5. Raise and activate the exact demo process. `whose unix id` is not reliable when two Chrome
#    instances share one process name, so match the pid manually.
frontmost_ok=0
for _ in 1 2 3 4 5 6 7 8 9 10 11 12 13 14 15 16; do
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
		if p is missing value then return "no"
		set frontmost of p to true
		repeat with w in (every window of p)
			try
				perform action "AXRaise" of w
			end try
		end repeat
		if frontmost of p then return "yes"
	end try
	return "no"
end tell
ASEOF
)"
  [ "$answer" = "yes" ] && { frontmost_ok=1; break; }
  sleep 0.3
done
if [ "$frontmost_ok" != "1" ]; then
  echo "[setup] demo Chrome window did not become frontmost" >&2
  exit 1
fi

echo "[setup] keybinding scene ready chrome_pid=$chrome_pid"
