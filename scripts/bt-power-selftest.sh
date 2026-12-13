#!/bin/bash
# The inputs this selftest reads, one list, repo-relative. scripts/selftests.sh --changed uses this
# mapping to select it; a selftest without a declaration is refused rather than assumed irrelevant.
# SELFTEST_INPUTS=scripts/bt-power.py,scripts/bt-power-selftest.sh
# Offline self-test for scripts/bt-power.py: no network, no build, no app, and no real Bluetooth.
#
# Why each case exists: this helper's whole job is to disturb the machine, so the cases that matter
# are the ones where it must refuse, and the ones that prove it did not touch the controller.
#   - the script runs against a file-backed stub backend, so "nothing was switched" is asserted as
#     *zero setter calls* rather than as "the state looks the same": a dry run that quietly switched
#     the controller off and on again leaves the same state behind, and the old check could not see it;
#   - a dry run must print the plan and call the setter zero times, which is the only way to rehearse
#     a cycle safely;
#   - `off` without --yes must refuse, because the switch disconnects every Bluetooth device;
#   - a connected Bluetooth keyboard must stop it even with --yes: the operator would be left without
#     a keyboard, and --force is the only way past that;
#   - a fixture must not stand in for the live list during a real switch: a stale "no devices" file
#     would otherwise hide a connected keyboard from the guard. Only --dry-run or the stub may use one;
#   - an unreadable, malformed or under-specified device list must not read as "no devices": "I could
#     not tell" is not "safe". That includes a recognisable section whose value has the wrong type
#     (`{"SPBluetoothDataType": null}`), because the shape promises more than the value delivers;
#   - a refused or dry-run cycle must leave a controller that was already off exactly as it found it:
#     recovery is armed by the off request, not by entering the cycle, and the refused-cycle case runs
#     against an initially-off stub to prove zero calls;
#   - a cycle whose off never confirms must still ask for on explicitly, because a request that timed
#     out may land afterwards and leave the controller off after the process exits;
#   - so must an error raised right after the off request (a broken pipe on stdout is the realistic
#     one): the restore has to run before that error continues to the caller;
#   - a section key is checked at every depth, because the real report nests them: a top-level check
#     alone accepts `{"SPBluetoothDataType":[{"device_not_connected":null}]}` as an empty list;
#   - the fixture-refusal case runs with the backend made unavailable, so a regression in that check
#     would refuse for lack of a controller instead of switching the operator's real hardware;
#   - a controller that ignores a request is a failure (exit 1), and a missing backend is INCOMPLETE
#     (exit 75), not a pass;
#   - the script must reject an unknown argument instead of silently doing something else.
#
# Usage: scripts/bt-power-selftest.sh        Exit 0 = every case held.

set -uo pipefail

script_dir=$(CDPATH= cd -- "$(dirname -- "$0")" && pwd)
helper="$script_dir/bt-power.py"
failures=0

pass() { printf 'ok   %s\n' "$1"; }
fail() { printf 'FAIL %s\n' "$1"; failures=$((failures + 1)); }

workdir=$(mktemp -d) || {
    echo "bt-power-selftest: mktemp failed, so no fixture can be written" >&2
    exit 1
}
trap 'rm -rf "$workdir"' EXIT

# Every case runs against the stub: no case may reach the real controller, and the log records what
# the script asked of it. `python3` inherits these.
mkdir -p "$workdir/stub" || { echo "bt-power-selftest: cannot create the stub dir" >&2; exit 1; }
export BT_POWER_STUB_LOG="$workdir/stub/calls.log"
export BT_POWER_STUB_STATE="$workdir/stub/state"

reset_stub() {
    : >"$BT_POWER_STUB_LOG"
    printf '1\n' >"$BT_POWER_STUB_STATE"
}
calls() {
    if [ -s "$BT_POWER_STUB_LOG" ]; then paste -sd, "$BT_POWER_STUB_LOG"; else printf '(none)'; fi
}
call_count() { awk 'END { print NR }' "$BT_POWER_STUB_LOG"; }
stub_state() { cat "$BT_POWER_STUB_STATE" 2>/dev/null || printf '?'; }

fixture() {
    cat >"$workdir/$1" || {
        echo "bt-power-selftest: cannot write the fixture $1" >&2
        exit 1
    }
}

fixture mouse.json <<'EOF'
{"SPBluetoothDataType": [{"device_connected": [{"MCHOSE G3 V2": {"device_minorType": "Mouse"}}]}]}
EOF
fixture keyboard.json <<'EOF'
{"SPBluetoothDataType": [{"device_connected": [{"Magic Keyboard": {"device_minorType": "Keyboard"}}, {"MCHOSE G3 V2": {"device_minorType": "Mouse"}}]}]}
EOF
fixture none.json <<'EOF'
{"SPBluetoothDataType": [{"device_not_connected": [{"ATK A9 SE": {"device_minorType": "Mouse"}}]}]}
EOF
fixture broken.json <<'EOF'
{"SPBluetoothDataType": [
EOF
fixture no-section.json <<'EOF'
{}
EOF
fixture no-type.json <<'EOF'
{"SPBluetoothDataType": [{"device_connected": [{"Mystery Device": {}}]}]}
EOF
fixture null-section.json <<'EOF'
{"SPBluetoothDataType": null}
EOF
fixture null-not-connected.json <<'EOF'
{"device_not_connected": null}
EOF
fixture null-nested.json <<'EOF'
{"SPBluetoothDataType": [{"device_not_connected": null}]}
EOF

run() { python3 "$helper" "$@"; }

# --- argument handling ---------------------------------------------------------------------------
if run --help >/dev/null 2>&1; then
    pass "--help exits 0"
else
    fail "--help did not exit 0"
fi

run off --yes --nonexistent-flag >/dev/null 2>&1
if [ $? -eq 2 ]; then
    pass "an unknown flag is a usage error"
else
    fail "an unknown flag was not rejected with exit 2"
fi

run cycle --json --yes --dry-run --devices-json="$workdir/mouse.json" >/dev/null 2>&1
if [ $? -eq 2 ]; then
    pass "--json is refused outside status"
else
    fail "--json outside status was not a usage error"
fi

# --- the guards, with zero setter calls -----------------------------------------------------------
reset_stub
out=$(run off --dry-run --devices-json="$workdir/mouse.json" 2>&1)
code=$?
if [ "$code" -eq 3 ] && printf '%s' "$out" | grep -q -- '--yes' && [ "$(call_count)" -eq 0 ]; then
    pass "off without --yes refuses, names --yes and switches nothing"
else
    fail "off without --yes did not refuse cleanly (exit $code, calls $(calls))"
fi

reset_stub
out=$(run off --yes --dry-run --devices-json="$workdir/keyboard.json" 2>&1)
code=$?
if [ "$code" -eq 3 ] && printf '%s' "$out" | grep -q "Magic Keyboard" && [ "$(call_count)" -eq 0 ]; then
    pass "a connected Bluetooth keyboard stops the switch and is named"
else
    fail "a connected keyboard did not stop the switch (exit $code, calls $(calls))"
fi

reset_stub
out=$(run off --yes --force --dry-run --devices-json="$workdir/keyboard.json" 2>&1)
code=$?
if [ "$code" -eq 0 ] && printf '%s' "$out" | grep -qi "proceeding because of --force" \
    && [ "$(call_count)" -eq 0 ]; then
    pass "--force proceeds past the keyboard guard and says so"
else
    fail "--force did not proceed past the keyboard guard (exit $code)"
fi

reset_stub
out=$(run off --yes --dry-run --devices-json="$workdir/broken.json" 2>&1)
code=$?
if [ "$code" -eq 3 ] && printf '%s' "$out" | grep -qi "unknown" && [ "$(call_count)" -eq 0 ]; then
    pass "an unparseable device list is unknown, not empty"
else
    fail "an unparseable device list was read as safe (exit $code)"
fi

reset_stub
out=$(run off --yes --dry-run --devices-json="$workdir/no-section.json" 2>&1)
code=$?
if [ "$code" -eq 3 ] && [ "$(call_count)" -eq 0 ]; then
    pass "a JSON object with no device_connected section is unknown, not empty"
else
    fail "a document with no device_connected section was read as safe (exit $code)"
fi

reset_stub
out=$(run off --yes --dry-run --devices-json="$workdir/no-type.json" 2>&1)
code=$?
if [ "$code" -eq 3 ] && printf '%s' "$out" | grep -q "without a device type" && [ "$(call_count)" -eq 0 ]; then
    pass "a connected device with no type is unknown, because a keyboard could be hiding in it"
else
    fail "a device without a type was read as safe (exit $code)"
fi

reset_stub
out=$(run off --yes --dry-run --devices-json="$workdir/null-section.json" 2>&1)
code=$?
if [ "$code" -eq 3 ] && [ "$(call_count)" -eq 0 ]; then
    pass "a known section with a null value is unusable, not an empty list"
else
    fail "a null SPBluetoothDataType was read as safe (exit $code)"
fi

reset_stub
out=$(run off --yes --dry-run --devices-json="$workdir/null-not-connected.json" 2>&1)
code=$?
if [ "$code" -eq 3 ] && [ "$(call_count)" -eq 0 ]; then
    pass "a null device_not_connected section is unusable, not an empty list"
else
    fail "a null device_not_connected was read as safe (exit $code)"
fi

reset_stub
out=$(run off --yes --dry-run --devices-json="$workdir/null-nested.json" 2>&1)
code=$?
if [ "$code" -eq 3 ] && [ "$(call_count)" -eq 0 ]; then
    pass "a nested null section is unusable too, not just a top-level one"
else
    fail "a nested null device_not_connected was read as safe (exit $code)"
fi

reset_stub
out=$(run off --yes --dry-run --devices-json="$workdir/none.json" 2>&1)
code=$?
if [ "$code" -eq 0 ] && printf '%s' "$out" | grep -q "no Bluetooth device is connected" \
    && [ "$(call_count)" -eq 0 ]; then
    pass "a list with nothing connected dry-runs cleanly"
else
    fail "an empty connected list was not handled (exit $code)"
fi

# --- the fixture may not stand in for a real switch -----------------------------------------------
reset_stub
# The stub log is unset so the script sees production arguments, but the backend is made unavailable:
# if this check ever regressed, the command would refuse for lack of a controller instead of switching
# the real one. A self-test that could disconnect the operator's devices by failing is not a self-test.
out=$(env -u BT_POWER_STUB_LOG -u BT_POWER_STUB_STATE BT_POWER_STUB_MISSING=1 python3 "$helper" \
    off --yes --devices-json="$workdir/keyboard.json" 2>&1)
code=$?
if [ "$code" -eq 2 ] && printf '%s' "$out" | grep -q "dry-run" && [ "$(call_count)" -eq 0 ]; then
    pass "a fixture is refused for a real switch, so it cannot hide a keyboard"
else
    fail "a fixture was accepted for a real switch (exit $code)"
fi

# --- the plan ------------------------------------------------------------------------------------
reset_stub
printf '0\n' >"$BT_POWER_STUB_STATE"
run cycle --devices-json="$workdir/mouse.json" >/dev/null 2>&1
code=$?
if [ "$code" -eq 3 ] && [ "$(call_count)" -eq 0 ] && [ "$(stub_state)" = "0" ]; then
    pass "a refused cycle leaves an already-off controller off, with zero calls"
else
    fail "a refused cycle touched the controller (exit $code, calls $(calls), state $(stub_state))"
fi

reset_stub
out=$(run cycle --yes --dry-run --devices-json="$workdir/mouse.json" 2>&1)
code=$?
if [ "$code" -eq 0 ] && printf '%s' "$out" | grep -q "MCHOSE G3 V2" \
    && printf '%s' "$out" | grep -q "would switch Bluetooth off" \
    && printf '%s' "$out" | grep -q "would switch Bluetooth on" \
    && [ "$(call_count)" -eq 0 ]; then
    pass "a dry cycle names the device, both transitions, and calls the setter zero times"
else
    fail "a dry cycle did not print the plan it would follow (exit $code, calls $(calls))"
fi

# --- the stub backend: what the script actually asked for ----------------------------------------
reset_stub
run off --yes --devices-json="$workdir/mouse.json" --settle=0 >/dev/null 2>&1
code=$?
if [ "$code" -eq 0 ] && [ "$(calls)" = "set 0" ] && [ "$(stub_state)" = "0" ]; then
    pass "off asks the controller once and confirms it"
else
    fail "off did not issue exactly one off request (exit $code, calls $(calls), state $(stub_state))"
fi

reset_stub
out=$(run cycle --yes --devices-json="$workdir/mouse.json" --settle=0 2>&1)
code=$?
if [ "$code" -eq 0 ] && [ "$(calls)" = "set 0,set 1" ] && [ "$(stub_state)" = "1" ] \
    && printf '%s' "$out" | grep -q "cycle complete"; then
    pass "cycle switches off and back on, in that order"
else
    fail "cycle did not restore the controller (exit $code, calls $(calls), state $(stub_state))"
fi

reset_stub
printf '0\n' >"$BT_POWER_STUB_STATE"
run on --settle=0 >/dev/null 2>&1
code=$?
if [ "$code" -eq 0 ] && [ "$(calls)" = "set 1" ] && [ "$(stub_state)" = "1" ]; then
    pass "on switches the controller back on"
else
    fail "on did not switch the controller back on (exit $code, calls $(calls))"
fi

reset_stub
run on --always-issue --settle=0 >/dev/null 2>&1
code=$?
if [ "$code" -eq 0 ] && [ "$(calls)" = "set 1" ]; then
    pass "on --always-issue re-sends the request even when the controller reads on"
else
    fail "on --always-issue did not re-send the request (exit $code, calls $(calls))"
fi

reset_stub
out=$(run on --dry-run 2>&1)
code=$?
if [ "$code" -eq 0 ] && [ "$(call_count)" -eq 0 ]; then
    pass "on --dry-run touches nothing"
else
    fail "on --dry-run switched something (exit $code, calls $(calls))"
fi

# --- failures are failures -----------------------------------------------------------------------
reset_stub
out=$(env BT_POWER_STUB_IGNORE=1 BT_POWER_STUB_TIMEOUT=0.3 python3 "$helper" \
    off --yes --devices-json="$workdir/mouse.json" --settle=0 2>&1)
code=$?
if [ "$code" -eq 1 ] && [ "$(calls)" = "set 0" ] && [ "$(stub_state)" = "1" ]; then
    pass "a controller that ignores the request is exit 1, not a pass"
else
    fail "an unconfirmed switch was not a failure (exit $code, calls $(calls), state $(stub_state))"
fi

reset_stub
out=$(env BT_POWER_STUB_IGNORE=1 BT_POWER_STUB_TIMEOUT=0.3 python3 "$helper" \
    cycle --yes --devices-json="$workdir/mouse.json" --settle=0 2>&1)
code=$?
if [ "$code" -eq 1 ] && [ "$(calls)" = "set 0,set 1" ] && [ "$(stub_state)" = "1" ]; then
    pass "a cycle whose off never confirms still re-requests on, because a late off may land"
else
    fail "a cycle with an unconfirmed off did not re-request on (exit $code, calls $(calls))"
fi

reset_stub
out=$(env BT_POWER_STUB_RAISE_AFTER_SET=0 python3 "$helper" \
    cycle --yes --devices-json="$workdir/mouse.json" --settle=0 2>&1)
code=$?
if [ "$code" -ne 0 ] && [ "$(calls)" = "set 0,set 1" ] && [ "$(stub_state)" = "1" ]; then
    pass "an error right after the off request still ends with the controller on"
else
    fail "a post-off error left the controller off (exit $code, calls $(calls), state $(stub_state))"
fi

reset_stub
run off --yes --devices-json="$workdir/mouse.json" --settle=601 >/dev/null 2>&1
code=$?
if [ "$code" -eq 2 ] && [ "$(call_count)" -eq 0 ]; then
    pass "an unrepresentable --settle is a usage error before anything is switched"
else
    fail "--settle=601 was not refused up front (exit $code, calls $(calls))"
fi

reset_stub
out=$(env BT_POWER_STUB_MISSING=1 python3 "$helper" status --json 2>&1)
code=$?
if [ "$code" -eq 75 ]; then
    pass "status without a backend is INCOMPLETE (exit 75), not a pass"
else
    fail "status without a backend returned $code"
fi

reset_stub
out=$(env BT_POWER_STUB_MISSING=1 python3 "$helper" \
    off --yes --devices-json="$workdir/mouse.json" --settle=0 2>&1)
code=$?
if [ "$code" -eq 75 ] && [ "$(call_count)" -eq 0 ]; then
    pass "off without a backend is INCOMPLETE and switches nothing"
else
    fail "off without a backend returned $code with $(calls)"
fi

# --- status is read-only -------------------------------------------------------------------------
reset_stub
out=$(run status --json 2>&1)
code=$?
if [ "$code" -eq 0 ] && printf '%s' "$out" | grep -q '"state": 1' && [ "$(call_count)" -eq 0 ]; then
    pass "status reports the controller and calls the setter zero times"
else
    fail "status did not report the state (exit $code, out '$out')"
fi

if [ "$failures" -ne 0 ]; then
    printf 'bt-power-selftest: %d case(s) failed\n' "$failures" >&2
    exit 1
fi

printf 'bt-power-selftest: every case held\n'
