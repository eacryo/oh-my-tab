#!/bin/bash
# E2E_REPLACES_INSTANCE=1
# E2E_CHANGES_PREFS=1
# E2E_STEALS_FOCUS=1
#
# The device plug/unplug monitor must still deliver device events after the mouse tap restarts.
#
# Regression this asserts away (PR #12, 2026-12-13): the monitor moved the process-wide IOHIDManager
# from the dead tap generation's run loop to the new one and then delivered nothing at all. Only
# `attribution-miss` noticed a reconnect, on the next input event, and per-device settings were not
# applied in that window. The fix gives the monitor its own long-lived thread, so a tap restart never
# touches it.
#
# Shape: launch with the Mouse page open, require a frame that says both the monitor and the tap are
# running, then toggle Mouse control off/on twice. Each half is asserted on a *newer* frame: a frame
# after the click that says the tap stopped, then a frame that carries both a higher generation and a
# running tap. Only then is the Bluetooth controller powered off, and the removal callback must arrive
# in a frame that already carries the restarted generation. A monitor that died with the old tap
# cannot produce that callback, and a first start that never restarted the tap cannot satisfy the
# generation checks.
#
# Why one controller cycle and not two: a BLE mouse usually needs a press to come back after the
# controller powers up, so a scenario that depended on it would need a person. The removal is the
# event that proves delivery, and it needs the device present only at the start. The matching half is
# reported separately and recorded as NOT RUN when the device does not come back.
#
# Disturbances, each its own authorisation: the run replaces the instance (`--include-instance`),
# changes the Bluetooth controller's power (`--include-prefs`) and clicks the settings window
# (`--include-focus`). It restores Bluetooth in its trap, only touches an instance it still owns, and
# leaves a clean app behind.

set -uo pipefail

repo_dir="$(cd "$(dirname "$0")/../.." && pwd)"
work_dir="$(mktemp -d)" || { echo "e2e plug-monitor: mktemp failed"; exit 1; }
# Registered before any precondition: a NOT RUN path must not leave a directory behind.
cleanup_dir() { rm -rf "$work_dir"; }
trap cleanup_dir EXIT

state_file="$work_dir/state.json"
devices_file="${state_file}.devices"
pointers_file="$work_dir/pointers.json"
bt_power="$repo_dir/scripts/bt-power.py"
config_file="$HOME/.config/oh-my-tab/config.toml"

app_pid=""
app_started=""
toggled_once=0
mouse_enabled_before=1
bt_off_attempted=0

fail() { echo "e2e plug-monitor: FAIL: $*" >&2; exit 1; }

command -v cua-driver >/dev/null 2>&1 || { echo "NOT RUN: cua-driver is not in PATH"; exit 0; }
cua-driver status >/dev/null 2>&1 || { echo "NOT RUN: the cua-driver daemon is not running"; exit 0; }
[ -x "$bt_power" ] || fail "scripts/bt-power.py is missing or not executable"

# --- preconditions, all before the machine is disturbed -------------------------------------------
# The subject: a paired Bluetooth pointer. A Bluetooth keyboard means the controller switch would
# refuse, so it is refused here, before the instance is replaced. The names are kept as JSON so they
# survive spaces and so the reconnect check compares the whole set once.
if ! "$bt_power" status --json 2>/dev/null | python3 -c '
import json, sys
try:
    state = json.load(sys.stdin)
except ValueError:
    raise SystemExit(1)
devices = state.get("connected") or []
keyboards = [d.get("name") for d in devices if (d.get("type") or "").lower() == "keyboard"]
pointers = [d.get("name") for d in devices
            if (d.get("type") or "").lower() in ("mouse", "trackpad")]
if state.get("state") != 1 or not pointers or keyboards:
    raise SystemExit(1)
json.dump(sorted(set(pointers)), sys.stdout)
' >"$pointers_file"; then
    echo "e2e plug-monitor: no connected Bluetooth mouse/trackpad, or a Bluetooth keyboard is in use"
    echo "NOT RUN: needs a paired Bluetooth pointing device connected before the run"
    exit 0
fi

# The scenario forces a tap restart by toggling Mouse control; with gestures enabled the tap may
# outlive that toggle, and with mouse control off the first click would switch it on instead. Both
# are NOT RUN, not failures: they describe the machine's configuration, not the product.
if ! python3 - "$config_file" <<'PYEOF'
import sys
try:
    import tomllib
    with open(sys.argv[1], "rb") as handle:
        mouse = tomllib.load(handle).get("mouse", {})
except (FileNotFoundError, tomllib.TOMLDecodeError):
    raise SystemExit(1)
raise SystemExit(0 if mouse.get("enabled") and not mouse.get("gestures_enabled") else 1)
PYEOF
then
    echo "NOT RUN: needs mouse control on and gestures off, so toggling the switch really restarts the tap"
    exit 0
fi

mouse_enabled_before="$(python3 - "$config_file" <<'PYEOF'
import sys
try:
    import tomllib
    with open(sys.argv[1], "rb") as handle:
        print(1 if tomllib.load(handle).get("mouse", {}).get("enabled") else 0)
except (FileNotFoundError, tomllib.TOMLDecodeError):
    print(1)
PYEOF
)"

# --- helpers -------------------------------------------------------------------------------------
# Read the frame once and print typed fields. The values come from a JSON document, so they are
# parsed and type-checked here and never spliced into an expression: a tampered state file can only
# produce a value that fails a comparison.
read_frame() {
    python3 - "$devices_file" <<'PY'
import json, sys
try:
    with open(sys.argv[1]) as handle:
        d = json.load(handle)
except (FileNotFoundError, ValueError):
    raise SystemExit(2)
out = []
for name in ("seq", "pid", "tap_generation", "matching", "removal"):
    value = d.get(name)
    if not isinstance(value, int) or isinstance(value, bool):
        raise SystemExit(2)
    out.append(str(value))
for name in ("tap_running", "monitor"):
    value = d.get(name)
    if name == "tap_running" and not isinstance(value, bool):
        raise SystemExit(2)
    if name == "monitor" and not isinstance(value, str):
        raise SystemExit(2)
    out.append("true" if value is True else "false" if value is False else str(value))
print(" ".join(out))
PY
}

# Field order: seq pid generation matching removal running monitor
frame_seq() { echo "${1%% *}"; }
frame_pid() { local f="${1#* } "; echo "${f%% *}"; }
frame_generation() { local f="${1#* } "; f="${f#* } "; echo "${f%% *}"; }
frame_matching() { local f="${1#* } "; f="${f#* } "; f="${f#* } "; echo "${f%% *}"; }
frame_removal() { local f="${1#* } "; f="${f#* } "; f="${f#* } "; f="${f#* } "; echo "${f%% *}"; }
frame_running() { local f="${1#* } "; f="${f#* } "; f="${f#* } "; f="${f#* } "; f="${f#* } "; echo "${f%% *}"; }
frame_monitor() { local f="${1#* } "; f="${f#* } "; f="${f#* } "; f="${f#* } "; f="${f#* } "; f="${f#* } "; echo "${f%% *}"; }

# wait_frame <timeout> <predicate> : the predicate is a bash function over one frame, and every wait
# requires the frame to belong to this run's process.
wait_frame() {
    local deadline=$((SECONDS + $1)) frame
    while [ "$SECONDS" -lt "$deadline" ]; do
        if frame="$(read_frame 2>/dev/null)"; then
            if [ "$(frame_pid "$frame")" = "$app_pid" ] && "$2" "$frame"; then
                return 0
            fi
        fi
        sleep 0.2
    done
    return 1
}

p_running() { [ "$(frame_monitor "$1")" = "running" ] && [ "$(frame_running "$1")" = "true" ]; }
p_stopped_since() { [ "$(frame_seq "$1")" -gt "$2" ] && [ "$(frame_running "$1")" = "false" ]; }
p_restarted() {
    [ "$(frame_seq "$1")" -gt "$2" ] &&
        [ "$(frame_running "$1")" = "true" ] &&
        [ "$(frame_generation "$1")" -gt "$3" ]
}

# 0 = clicked, 1 = never found the control, 2 = the instance this run bound was replaced while
# waiting. The AX target is the confirmed pid, not the app name: a name can resolve to whatever
# instance currently runs, and a retry must never click an app this run does not own.
toggle_mouse_control() {
    local name deadline=$((SECONDS + 30))
    # The window is opened by --open-settings and can need a moment; a click attempted before its
    # AX tree exists fails as "no name matched", which is a launch-timing race, not a product state.
    while [ "$SECONDS" -lt "$deadline" ]; do
        for name in "启用鼠标控制" "Enable mouse control" "Mouse control" "鼠标控制"; do
            # Re-checked per attempt, not per round: a replacement between two labels must end the
            # retry immediately rather than send the remaining labels to the old pid.
            if ! owns_instance; then
                return 2
            fi
            if cua-driver call run_steps "{\"steps\":[{\"click\":{\"pid\":$app_pid,\"role\":\"checkbox\",\"name\":\"$name\"}}]}" >/dev/null 2>&1; then
                return 0
            fi
        done
        sleep 0.5
    done
    return 1
}

owns_instance() {
    # The repository's rule is pid *and* start time: a pid can be reused, a pid plus start time cannot.
    if [ -n "$app_started" ]; then
        "$repo_dir/scripts/dev-restart.sh" --identity-expects="$app_pid,$app_started" >/dev/null 2>&1
    else
        "$repo_dir/scripts/dev-restart.sh" --identity-expects="$app_pid" >/dev/null 2>&1
    fi
}

restore_state() {
    local status=$? restore_failed=0 ours=0 lost=0
    trap - EXIT
    # Only an instance this run started may be touched, and ownership is re-read rather than cached:
    # another worktree may legitimately have replaced it during the run. Losing it is reported even
    # when it is discovered here, in the cleanup: the verdict would otherwise describe an app that is
    # no longer running.
    if [ -n "$app_pid" ]; then
        if owns_instance; then ours=1; else lost=1; fi
    fi
    if [ "$ours" = "1" ] && [ "$toggled_once" = "1" ] && [ "$mouse_enabled_before" = "1" ]; then
        toggle_mouse_control >/dev/null 2>&1 || restore_failed=1
    fi
    # Bluetooth is only ours to restore when this run actually asked for a switch-off; --always-issue
    # compensates a switch-off whose confirmation timed out and may land late.
    if [ "$bt_off_attempted" = "1" ]; then
        "$bt_power" on --always-issue --settle=2 >/dev/null 2>&1 || restore_failed=1
    fi
    if [ "$ours" = "1" ] && ! owns_instance; then
        lost=1
        ours=0
    fi
    if [ "$lost" = "1" ]; then
        echo "e2e plug-monitor: the instance this run drove was replaced; its result describes an app that is no longer running" >&2
        [ "$status" -ne 0 ] || status=1
    fi
    if [ "$ours" = "1" ]; then
        "$repo_dir/scripts/dev-restart.sh" --no-onboarding >/dev/null 2>&1 || restore_failed=1
    fi
    rm -rf "$work_dir"
    if [ "$restore_failed" = "1" ]; then
        echo "e2e plug-monitor: the restore did not complete (Bluetooth, mouse control or the app)" >&2
        [ "$status" -ne 0 ] || status=1
    fi
    exit "$status"
}
trap restore_state EXIT

# --- run -----------------------------------------------------------------------------------------
restart_out="$("$repo_dir/scripts/dev-restart.sh" --e2e-state="$state_file" --no-onboarding --open-settings=mouse 2>&1)"
echo "$restart_out" | grep -q "^restart ok" || {
    echo "$restart_out" | tail -20 >&2
    fail "dev-restart.sh did not bring the app up"
}
app_pid="$(printf '%s\n' "$restart_out" | sed -n 's/^restart ok (app pid \([0-9][0-9]*\).*/\1/p' | head -1)"
[ -n "$app_pid" ] || fail "could not read the app pid from dev-restart.sh output"
# Bind the run to the start time as well: a reused pid is not this run's instance.
identity_out="$("$repo_dir/scripts/dev-restart.sh" --whose-instance 2>&1)"
identity_code=$?
[ "$identity_code" -eq 0 ] || fail "could not confirm the instance after the restart (--whose-instance exit $identity_code)"
identity_pid="$(printf '%s\n' "$identity_out" | sed -n 's/^instance: pid \([0-9][0-9]*\),.*/\1/p' | head -1)"
app_started="$(printf '%s\n' "$identity_out" | sed -n 's/^instance: pid [0-9]*, started //p' | head -1)"
[ "$identity_pid" = "$app_pid" ] || fail "the running instance is not the one this run started (pid ${identity_pid:-none} != $app_pid)"
[ -n "$app_started" ] || fail "could not read the instance start time from --whose-instance"
echo "  app pid: $app_pid (started $app_started)"

# The first frame must say both the monitor and the tap are running: the monitor starts before the
# tap's final admission, so "the monitor is running" alone would let a tap that never restarted look
# like a restart later.
wait_frame 60 p_running || fail "the monitor and tap never reported running for pid $app_pid"
frame="$(read_frame)"
generation_before="$(frame_generation "$frame")"
echo "  monitor and tap running, generation $generation_before"

owns_instance || fail "the instance this run started is not the running one"
echo "restarting the tap twice"
seq_before_off="$(frame_seq "$frame")"
toggle_mouse_control
case $? in
    0) ;;
    2) fail "the instance this run bound was replaced while waiting for Mouse control" ;;
    *) fail "could not toggle Mouse control (no checkbox matched the known labels)" ;;
esac
toggled_once=1
p_stopped_after_click() { p_stopped_since "$1" "$seq_before_off"; }
wait_frame 30 p_stopped_after_click || fail "Mouse control off did not publish a stopped tap"
frame="$(read_frame)"
generation_off="$(frame_generation "$frame")"
seq_off="$(frame_seq "$frame")"
owns_instance || fail "the instance this run started is not the running one (before the second click)"
toggle_mouse_control
case $? in
    0) ;;
    2) fail "the instance this run bound was replaced while waiting for Mouse control (second click)" ;;
    *) fail "could not toggle Mouse control back on" ;;
esac
toggled_once=0
p_restarted_after_click() { p_restarted "$1" "$seq_off" "$generation_before"; }
wait_frame 30 p_restarted_after_click || fail "Mouse control on did not publish a new, running tap"
frame="$(read_frame)"
generation_restarted="$(frame_generation "$frame")"
echo "  tap generation $generation_before -> $generation_off -> $generation_restarted"

# Baselines from one frame; the removal must arrive in a frame that already carries the restarted
# generation.
owns_instance || fail "the instance this run started is not the running one (before the device event)"
before_seq="$(frame_seq "$frame")"
before_removal="$(frame_removal "$frame")"

bt_off_attempted=1
"$bt_power" off --yes --settle=4 >/dev/null 2>&1 || fail "Bluetooth could not be switched off"
removal_after_restart() {
    [ "$(frame_seq "$1")" -gt "$before_seq" ] &&
        [ "$(frame_removal "$1")" -gt "$before_removal" ] &&
        [ "$(frame_monitor "$1")" = "running" ] &&
        [ "$(frame_generation "$1")" -ge "$generation_restarted" ]
}
wait_frame 30 removal_after_restart || fail "no removal callback after the controller cycled"
echo "  removal delivered: $(frame_removal "$(read_frame)") (was $before_removal)"

# The matching half: reported separately and recorded as NOT RUN when the device does not come back.
# Only a *pointer* from the precondition counts as "the subject reconnected"; a headset returning must
# not turn a missing matching into a failure.
matching_note="not observed (the device did not reconnect without a press)"
matching_verdict=1
frame="$(read_frame)"
before_matching="$(frame_matching "$frame")"
# A failed power-on is this run's own failure to report, not "the device stayed away".
"$bt_power" on --always-issue --settle=4 >/dev/null 2>&1 \
    || fail "Bluetooth could not be switched back on (the controller refused the power-on)"
matching_grew() { [ "$(frame_matching "$1")" -gt "$before_matching" ]; }
if wait_frame 30 matching_grew; then
    matching_note="delivered ($(frame_matching "$(read_frame)"))"
    matching_verdict=0
else
    # Only a successful query that shows the subject absent is "it did not reconnect"; a failed
    # query is a different fact and is reported as such.
    status_out="$("$bt_power" status --json 2>/dev/null)"
    status_code=$?
    if [ "$status_code" -ne 0 ]; then
        reconnect_state="unknown"
    else
        reconnect_state="$(printf '%s' "$status_out" | python3 -c '
import json, sys
try:
    with open(sys.argv[1]) as handle:
        wanted = set(json.load(handle))
    state = json.load(sys.stdin)
except Exception:
    print("unknown")
    raise SystemExit(0)
if state.get("connected_error"):
    print("unknown")
elif state.get("state") == 0:
    print("off")
elif state.get("state") != 1:
    print("unknown")
else:
    connected = {d.get("name") for d in (state.get("connected") or [])}
    print("subject" if wanted & connected else "absent")
' "$pointers_file")" || reconnect_state="unknown"
    fi
    case "$reconnect_state" in
        subject) fail "the subject reconnected but no matching callback arrived" ;;
        unknown) fail "the Bluetooth device list could not be read while checking the reconnect" ;;
        off) fail "Bluetooth is off after the power-on request" ;;
        absent) : ;;  # the subject really did not come back: the matching half is NOT RUN
    esac
fi

owns_instance || fail "the instance this run started is no longer the running one (at the verdict)"
echo "e2e plug-monitor: PASS: after the tap restarted (generation $generation_before -> $generation_restarted) the monitor still delivered a removal"
if [ "$matching_verdict" -ne 0 ]; then
    echo "NOT RUN: the matching half: $matching_note"
fi
