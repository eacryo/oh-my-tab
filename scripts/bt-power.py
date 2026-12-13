#!/usr/bin/env python3
"""Switch the Bluetooth controller off and on, so a device reconnect can be driven by a script.

Why this exists: `src/mouse/device.rs`'s plug/unplug monitor can only be told apart from a monitor
that silently stopped delivering by a real HID device that appears and disappears. A person powering
a mouse off by hand does that, but not at a reproducible moment and not without a person. The
controller's own power switch does the same thing to the app -- every Bluetooth device is removed and
re-added -- and it is reachable from a script: the private
`IOBluetoothPreferenceSetControllerPowerState` works without root and reports its state back, so the
sequence can be run and read the same way twice.

Disturbance: `off` and `cycle` disconnect **every** Bluetooth device for the settle time -- a mouse, a
trackpad, headphones. That is a change to system state, the same class as the `E2E_CHANGES_PREFS`
scenarios, so the gate never runs this script; it is a manual / M2 helper. It refuses while a
Bluetooth keyboard is connected, because powering the controller off would leave the operator with no
keyboard at all.

Usage:
  scripts/bt-power.py status [--json]
  scripts/bt-power.py off    --yes [--force] [--settle=SECONDS] [--dry-run] [--devices-json=PATH]
  scripts/bt-power.py on     [--settle=SECONDS] [--dry-run] [--always-issue]
  scripts/bt-power.py cycle  --yes [--force] [--settle=SECONDS] [--dry-run] [--devices-json=PATH]

  --yes            consent to disconnecting every Bluetooth device (required by off and cycle)
  --force          proceed although a Bluetooth keyboard is connected, or the device list is unknown
  --settle=N       seconds to wait **after the controller confirms the new state**, so devices have
                   time to come back (default 8). It is not the confirmation bound: the controller's
                   own transition is waited for separately, for at most CONFIRM_TIMEOUT seconds.
  --dry-run        print what would happen and change nothing; the guards still run
  --devices-json=PATH
                   read the connected-device list from this file instead of `system_profiler`. A
                   fixture may stand in for the live list **only** when nothing can be switched for
                   real: with `--dry-run`, or under the test backend below. Anything else is refused,
                   because a stale fixture must never be able to hide a connected keyboard from the
                   guard of a real switch.
  --json           `status` only: print one JSON object instead of the human line

  The last line of a cycle reports what is connected at that moment. A BLE device that was
  disconnected may take tens of seconds, or one button press, to reconnect; --settle bounds the wait,
  it does not promise the device is back.

Test backend (used by scripts/bt-power-selftest.sh, never needed in normal use). When
`BT_POWER_STUB_LOG` names a file, the controller is replaced by a file-backed stand-in that appends
one `set <0|1>` line per request and keeps its state beside the log. `BT_POWER_STUB_MISSING=1` makes
the backend unavailable, which is how the "no Bluetooth here" path (exit 75) is exercised.
`BT_POWER_STUB_IGNORE=1` makes the stub record a request without acting on it, and
`BT_POWER_STUB_TIMEOUT` shortens the confirmation bound, so the "did not confirm" path is testable
without an 8-second wait. The stub can only make this tool touch nothing; it cannot skip a guard.

Exit status:
  0  the requested state was reached, or the dry run printed its plan
  1  the controller did not reach the requested state
  2  usage error
  3  refused: no --yes, a Bluetooth keyboard is connected, or the device list is unknown
  130 interrupted: the cycle restored the controller where it could
  75 cannot run here: the IOBluetooth power API is unavailable (INCOMPLETE, not a pass)
"""
import argparse
import ctypes
import json
import os
import subprocess
import sys
import time

FRAMEWORK = "/System/Library/Frameworks/IOBluetooth.framework/IOBluetooth"
CONFIRM_TIMEOUT = 8.0

EXIT_OK = 0
EXIT_STATE = 1
EXIT_USAGE = 2
EXIT_REFUSED = 3
EXIT_INTERRUPTED = 130
EXIT_INCOMPLETE = 75

STUB_LOG_ENV = "BT_POWER_STUB_LOG"
STUB_MISSING_ENV = "BT_POWER_STUB_MISSING"


class IOBluetoothBackend:
    """The real controller, through the private power API."""

    def __init__(self, library):
        self.library = library

    def state(self):
        return 1 if self.library.IOBluetoothPreferenceGetControllerPowerState() else 0

    def set(self, want):
        self.library.IOBluetoothPreferenceSetControllerPowerState(int(want))


class StubBackend:
    """A file-backed stand-in, so a test can prove what was asked of the controller.

    The state lives next to the log: the log is the record of every `set` the script issued, which is
    the thing a test needs to assert on -- comparing the controller's state before and after cannot
    tell "nothing happened" from "it was switched off and back on again".
    """

    def __init__(self, log_path):
        self.log_path = log_path
        self.state_path = os.environ.get("BT_POWER_STUB_STATE") or (log_path + ".state")
        try:
            with open(log_path, "a"):
                pass
        except OSError as exc:
            raise RuntimeError(f"cannot open the stub log {log_path}: {exc}")

    def state(self):
        try:
            with open(self.state_path) as handle:
                return 1 if handle.read().strip() == "1" else 0
        except OSError:
            return 1

    def set(self, want):
        with open(self.log_path, "a") as handle:
            handle.write(f"set {int(want)}\n")
        if os.environ.get("BT_POWER_STUB_RAISE_AFTER_SET") == str(int(want)):
            raise RuntimeError("injected failure after the request landed")
        if os.environ.get("BT_POWER_STUB_IGNORE"):
            return  # a controller that records the request and does nothing about it
        with open(self.state_path, "w") as handle:
            handle.write(f"{int(want)}\n")


def load_backend():
    """The controller backend, or (None, reason) when this environment has none."""
    if os.environ.get(STUB_MISSING_ENV):
        return None, f"{STUB_MISSING_ENV} was set, so no backend is available"
    stub_log = os.environ.get(STUB_LOG_ENV)
    if stub_log:
        try:
            return StubBackend(stub_log), None
        except RuntimeError as exc:
            return None, str(exc)
    try:
        library = ctypes.CDLL(FRAMEWORK)
        library.IOBluetoothPreferenceGetControllerPowerState.restype = ctypes.c_int
        library.IOBluetoothPreferenceSetControllerPowerState.argtypes = [ctypes.c_int]
        library.IOBluetoothPreferenceSetControllerPowerState.restype = None
    except (OSError, AttributeError) as exc:
        return None, f"the IOBluetooth power API is unavailable: {exc}"
    return IOBluetoothBackend(library), None


def stub_active():
    return bool(os.environ.get(STUB_LOG_ENV))


def connected_devices(path=None):
    """[(name, minor_type)] of the devices connected right now.

    Raises RuntimeError when the list cannot be read *or cannot be understood*: an unknown list is not
    an empty one, and the keyboard guard must not read "I could not tell" as "nothing is there".
    """
    if path is not None:
        try:
            with open(path, "rb") as handle:
                raw = handle.read()
        except OSError as exc:
            raise RuntimeError(f"cannot read {path}: {exc}")
    else:
        try:
            completed = subprocess.run(
                ["system_profiler", "SPBluetoothDataType", "-json"],
                capture_output=True,
                check=False,
                timeout=30,
            )
        except (OSError, subprocess.SubprocessError) as exc:
            raise RuntimeError(f"cannot run system_profiler: {exc}")
        if completed.returncode != 0:
            raise RuntimeError(f"system_profiler exited {completed.returncode}")
        raw = completed.stdout

    try:
        document = json.loads(raw)
    except ValueError as exc:
        raise RuntimeError(f"cannot parse the device list: {exc}")

    if not isinstance(document, dict):
        raise RuntimeError("the device list is not a JSON object")

    found = []
    saw_section = False
    # A real document from `system_profiler` with nothing connected has no `device_connected` list at
    # all, so an absent section is only "unknown" when the document carries no recognisable section.
    sections = {"SPBluetoothDataType": list, "device_not_connected": list, "controller_properties": dict}
    recognized = False

    def walk(node):
        nonlocal saw_section, recognized
        if isinstance(node, dict):
            for key, value in node.items():
                expected = sections.get(key)
                if expected is not None:
                    # Checked at every depth: the real report nests these inside SPBluetoothDataType,
                    # so a top-level check alone lets {"SPBluetoothDataType":[{"device_not_connected":
                    # null}]} through as an empty list.
                    if not isinstance(value, expected):
                        raise RuntimeError(f"{key} is not a {expected.__name__}, so the report is unusable")
                    recognized = True
                    walk(value)
                elif key == "device_connected":
                    saw_section = True
                    if not isinstance(value, list):
                        raise RuntimeError("device_connected is not a list")
                    for entry in value:
                        if not isinstance(entry, dict) or not entry:
                            raise RuntimeError("a connected device entry is not a named object")
                        for name, props in entry.items():
                            if not isinstance(name, str) or not name:
                                raise RuntimeError("a connected device has no name")
                            if not isinstance(props, dict):
                                raise RuntimeError(f"the properties of {name} are not an object")
                            kind = props.get("device_minorType")
                            if not isinstance(kind, str) or not kind.strip():
                                raise RuntimeError(
                                    f"{name} is connected without a device type, so a keyboard cannot "
                                    "be told apart from it"
                                )
                            found.append((name, kind))
                else:
                    walk(value)
        elif isinstance(node, list):
            for item in node:
                walk(item)

    walk(document)
    if not saw_section and not recognized:
        raise RuntimeError("the device list has no recognisable device section")
    return found


def describe(devices):
    if not devices:
        return "no Bluetooth device connected"
    return ", ".join(f"{name} ({kind})" for name, kind in devices)


def disconnecting(devices):
    if not devices:
        return "no Bluetooth device is connected"
    return "disconnecting " + describe(devices)


def warn(message):
    print(f"bt-power: {message}", file=sys.stderr)


def refuse(message):
    warn(f"refused: {message}")
    return EXIT_REFUSED


def confirm(backend, want):
    """Ask for a state and confirm it took: the preference call returns nothing."""
    backend.set(want)
    timeout = CONFIRM_TIMEOUT
    if stub_active():
        # Test-only: the confirmation bound is what makes a "did not confirm" case take 8 seconds.
        timeout = float(os.environ.get("BT_POWER_STUB_TIMEOUT", CONFIRM_TIMEOUT))
    deadline = time.monotonic() + timeout
    while time.monotonic() < deadline:
        if backend.state() == want:
            return True
        time.sleep(0.15)
    return backend.state() == want


def guard(devices_error, devices, args):
    """The reasons to stop before anything is switched off."""
    if devices_error is not None:
        if not args.force:
            return refuse(
                f"the connected device list is unknown ({devices_error}); --force if you have "
                "checked that no Bluetooth keyboard is in use"
            )
        warn(f"the connected device list is unknown ({devices_error}); proceeding because of --force")
        return None

    keyboards = [name for name, kind in devices if kind.lower() == "keyboard"]
    if keyboards and not args.force:
        return refuse(
            f"a Bluetooth keyboard is connected ({', '.join(keyboards)}); switching the controller "
            "off would leave you without a keyboard -- use --force only if another keyboard is at hand"
        )
    if keyboards:
        warn(f"a Bluetooth keyboard is connected ({', '.join(keyboards)}); proceeding because of --force")
    return None


def power_off(backend, args, devices, devices_error, on_request=None):
    refusal = guard(devices_error, devices, args)
    if refusal is not None:
        return refusal

    if not args.yes:
        return refuse(
            "off disconnects every Bluetooth device ("
            + describe(devices or [])
            + "); pass --yes to confirm"
        )

    if args.dry_run:
        print(f"dry run: would switch Bluetooth off; {disconnecting(devices or [])}")
        return EXIT_OK

    if backend is None:
        warn("no IOBluetooth power API here; nothing was switched")
        return EXIT_INCOMPLETE

    if backend.state() == 0:
        print("Bluetooth is already off")
        return EXIT_OK

    print(f"switching Bluetooth off; {disconnecting(devices or [])}")
    if on_request is not None:
        on_request()
    if not confirm(backend, 0):
        warn(f"the controller did not report off within {CONFIRM_TIMEOUT:.0f}s")
        return EXIT_STATE
    time.sleep(args.settle)
    print(f"Bluetooth off (confirmed); waited {args.settle}s for devices to drop")
    return EXIT_OK


def power_on(backend, args):
    if args.dry_run:
        print(f"dry run: would switch Bluetooth on and wait {args.settle}s for devices to return")
        return EXIT_OK

    if backend is None:
        warn("no IOBluetooth power API here; nothing was switched")
        return EXIT_INCOMPLETE

    if backend.state() == 1 and not args.always_issue:
        print("Bluetooth is already on")
        return EXIT_OK

    print("switching Bluetooth on")
    if not confirm(backend, 1):
        warn(f"the controller did not report on within {CONFIRM_TIMEOUT:.0f}s")
        return EXIT_STATE
    time.sleep(args.settle)
    print(f"Bluetooth on (confirmed); waited {args.settle}s for devices to return")
    return EXIT_OK


def connected_now(path):
    try:
        return describe(connected_devices(path))
    except RuntimeError as exc:
        return f"unknown ({exc})"


def restore_best_effort(backend, cause, always_issue=False):
    """Leave the controller on. Called when a cycle is interrupted or fails part way.

    `always_issue` is for a failed off-confirmation: the request may land after the timeout, so the
    state read here cannot be trusted and the on request has to be sent regardless.
    """
    if backend is None:
        return
    if not always_issue and backend.state() == 1:
        return
    warn(f"restoring Bluetooth after {cause}")
    if not confirm(backend, 1):
        warn("could not restore Bluetooth; switch it back on by hand")


def run_cycle(backend, args, devices, devices_error):
    # Recovery is armed by the off request itself, not by entering the cycle: a refused or dry-run
    # cycle must leave a controller that was already off exactly as it found it.
    armed = False
    completed = False

    def arm():
        nonlocal armed
        armed = True

    try:
        code = power_off(backend, args, devices, devices_error, on_request=arm)
        if code != EXIT_OK:
            if armed:
                # A late off can still land after a timeout, so re-request on rather than trusting
                # the state this moment happens to report.
                restore_best_effort(backend, "the off-transition did not confirm", always_issue=True)
            return code
        if not args.dry_run:
            print("waiting for the controller to come back")
        code = power_on(backend, args)
        if code == EXIT_OK:
            completed = True
        if code != EXIT_OK and armed:
            restore_best_effort(backend, "the on-transition did not confirm", always_issue=True)
            return code
        if args.dry_run:
            print("dry run complete; nothing was switched")
        else:
            print(f"cycle complete; connected now: {connected_now(args.devices_json)}")
        return code
    except KeyboardInterrupt:
        if armed and not completed:
            restore_best_effort(backend, "an interrupt", always_issue=True)
        return EXIT_INTERRUPTED
    except BaseException:
        # A broken pipe on stdout, or anything else, can happen after the controller was asked to go
        # off. Leaving it off is the one outcome a cycle must not produce, so restore before the
        # original error continues to the caller.
        if armed and not completed:
            try:
                restore_best_effort(backend, "an unexpected error", always_issue=True)
            except Exception:
                pass  # the original error is the one worth reporting
        raise


def status(backend, args, devices, devices_error):
    state = None if backend is None else backend.state()
    if args.json:
        payload = {
            "state": state,
            "connected": [{"name": name, "type": kind} for name, kind in (devices or [])],
        }
        if devices_error is not None:
            payload["connected_error"] = devices_error
        print(json.dumps(payload, ensure_ascii=False, sort_keys=True))
    else:
        print("controller: " + ("unavailable" if state is None else ("on" if state else "off")))
        if devices_error is not None:
            print(f"connected: unknown ({devices_error})")
        else:
            print(f"connected: {describe(devices or [])}")
    if backend is None:
        warn("no IOBluetooth power API here; the controller state is unavailable")
        return EXIT_INCOMPLETE
    return EXIT_OK


def main(argv):
    parser = argparse.ArgumentParser(
        add_help=True,
        description="Bluetooth controller power switch for M2 device checks.",
    )
    parser.add_argument("command", choices=["status", "off", "on", "cycle"])
    parser.add_argument("--yes", action="store_true", help="consent to disconnecting every Bluetooth device")
    parser.add_argument("--force", action="store_true", help="override the keyboard / unknown-list guard")
    parser.add_argument("--settle", type=int, default=8,
                        help="seconds to wait after the controller confirms (default 8)")
    parser.add_argument("--dry-run", action="store_true", help="print the plan and change nothing")
    parser.add_argument("--devices-json", default=None,
                        help="read the device list from this file (dry run or test backend only)")
    parser.add_argument(
        "--always-issue",
        action="store_true",
        help="on only: send the power-on request even if the controller already reads on, for a "
        "switch-off whose confirmation timed out and may land late",
    )
    parser.add_argument("--json", action="store_true", help="status only: print one JSON object")
    args = parser.parse_args(argv)

    if args.json and args.command != "status":
        parser.error("--json is only meaningful with status")
    if args.settle < 0 or args.settle > 600:
        parser.error("--settle must be between 0 and 600 seconds")
    if args.devices_json and args.command in ("off", "cycle") and not args.dry_run and not stub_active():
        parser.error(
            "--devices-json can stand in for the live list only under --dry-run or the test backend: "
            "a stale fixture must not be able to hide a connected keyboard from a real switch"
        )

    backend, backend_error = load_backend()

    # `on` needs no device list: when the list is unreadable, switching the controller back on is
    # exactly the recovery the operator wants, and an enumeration failure must not block it.
    devices, devices_error = None, None
    if args.command in ("off", "cycle", "status"):
        try:
            devices = connected_devices(args.devices_json)
        except RuntimeError as exc:
            devices_error = str(exc)

    if args.command == "status":
        return status(backend, args, devices, devices_error)

    if args.command == "on":
        return power_on(backend, args)

    if backend is None and not args.dry_run:
        warn(f"cannot switch Bluetooth here: {backend_error}")
        return EXIT_INCOMPLETE

    if args.command == "off":
        return power_off(backend, args, devices, devices_error)

    return run_cycle(backend, args, devices, devices_error)


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
