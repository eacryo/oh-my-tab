#!/usr/bin/env python3
"""Real-input choreography for the key-bindings promo scene.

Uses genuine CGEvent keyboard input so the binding engine and keystroke display both see the same
presses a user would make. Sequence: snapping first, then quick actions; lock screen is deliberately
not exercised.
"""
import ctypes
import subprocess
import sys
import time

cg = ctypes.CDLL("/System/Library/Frameworks/CoreGraphics.framework/CoreGraphics")
cg.CGEventCreateKeyboardEvent.restype = ctypes.c_void_p
cg.CGEventCreateKeyboardEvent.argtypes = [ctypes.c_void_p, ctypes.c_uint16, ctypes.c_bool]
cg.CGEventCreateMouseEvent.restype = ctypes.c_void_p
cg.CGEventCreateMouseEvent.argtypes = [ctypes.c_void_p, ctypes.c_uint32, ctypes.c_double, ctypes.c_double, ctypes.c_uint32]
cg.CGEventSetFlags.argtypes = [ctypes.c_void_p, ctypes.c_uint64]
cg.CGEventPost.argtypes = [ctypes.c_uint32, ctypes.c_void_p]
cg.CGEventSourceCreate.restype = ctypes.c_void_p
cg.CGEventSourceCreate.argtypes = [ctypes.c_int32]
cf = ctypes.CDLL("/System/Library/Frameworks/CoreFoundation.framework/CoreFoundation")
cf.CFRelease.argtypes = [ctypes.c_void_p]

FLAG_CONTROL = 0x40000
FLAG_OPTION = 0x80000
HID = 0
SRC = cg.CGEventSourceCreate(1)  # hidSystemState

VK_CONTROL = 59
VK_OPTION = 58
VK_D = 2
VK_E = 14
VK_I = 34
VK_LEFT, VK_RIGHT, VK_DOWN, VK_UP = 123, 124, 125, 126


def post(ev):
    cg.CGEventPost(HID, ev)
    cf.CFRelease(ev)


def key(code, down, flags):
    ev = cg.CGEventCreateKeyboardEvent(SRC, code, down)
    cg.CGEventSetFlags(ev, flags)
    post(ev)


def mouse_move(x, y):
    ev = cg.CGEventCreateMouseEvent(SRC, 5, x, y, 0)  # mouseMoved
    post(ev)


def tap_key(code, flags, pause=0.05):
    key(code, True, flags)
    time.sleep(0.035)
    key(code, False, flags)
    time.sleep(pause)


def option_press(code):
    key(VK_OPTION, True, FLAG_OPTION)
    time.sleep(0.12)
    tap_key(code, FLAG_OPTION)
    time.sleep(0.06)
    key(VK_OPTION, False, 0)
    time.sleep(0.08)


def double_control():
    for _ in range(2):
        key(VK_CONTROL, True, FLAG_CONTROL)
        time.sleep(0.045)
        key(VK_CONTROL, False, 0)
        time.sleep(0.12)


def run_osa(script):
    return subprocess.run(["osascript", "-e", script], capture_output=True, text=True, timeout=2)


def parse_id_list(text):
    return {int(part.strip()) for part in text.replace("\n", ",").split(",") if part.strip().isdigit()}


def finder_window_ids():
    script = '''tell application "Finder"
set out to ""
repeat with i from 1 to count of windows
set out to out & (id of window i as text) & ","
end repeat
return out
end tell'''
    try:
        result = run_osa(script)
    except Exception:
        return set()
    return parse_id_list(result.stdout) if result.returncode == 0 else set()


def tidy_finder_window_chrome():
    """Hide Finder chrome that would otherwise publish user-specific sidebar entries or the /tmp path.

    This is done through the View menu rather than extra keystrokes so the keystroke-display overlay
    continues to show only the binding under test. The state is attached to the throwaway folder's
    window/view state, not to the user's home folder.
    """
    script = '''tell application "System Events"
tell process "Finder"
try
set viewMenu to menu 1 of menu bar item "View" of menu bar 1
repeat with itemName in {"Hide Sidebar", "Hide Path Bar", "Hide Status Bar"}
try
if exists menu item itemName of viewMenu then click menu item itemName of viewMenu
end try
end repeat
end try
end tell
end tell'''
    try:
        run_osa(script)
    except Exception:
        pass


def steer_new_finder_window(before_file, demo_folder):
    """Move only the newly created Finder window to the clean fixture folder.

    The quick action's Cmd+N semantics mean Finder chooses its default folder. For a promo take that
    default is the user's real home directory, so the recording would otherwise publish personal
    filenames. IDs are compared rather than trusting the front window: a failure must never retarget
    a pre-existing user window.
    """
    try:
        before_text = open(before_file, encoding="utf-8").read()
    except OSError:
        return
    before = parse_id_list(before_text.replace("|", ","))
    deadline = time.monotonic() + 2.2
    while time.monotonic() < deadline:
        new_ids = sorted(finder_window_ids() - before, reverse=True)
        if new_ids:
            wid = new_ids[0]
            script = f'''tell application "Finder"
try
set target of (first window whose id is {wid}) to POSIX file "{demo_folder}"
end try
end tell'''
            try:
                result = run_osa(script)
                if result.returncode == 0:
                    log(f"new Finder window {wid} steered to the demo folder")
                    tidy_finder_window_chrome()
                    return
            except Exception:
                pass
            return
        time.sleep(0.1)
    log("warning: no new Finder window id appeared; leaving it untouched")


def log(msg):
    print(f"[keybind-choreo] {msg}", flush=True)


def main():
    finder_before_file = sys.argv[1] if len(sys.argv) > 1 else ""
    finder_demo_folder = sys.argv[2] if len(sys.argv) > 2 else ""

    log("settling")
    time.sleep(1.2)

    # Window snapping. Keep the tour focused on arrangements: a minimized window stops being the
    # focused window, so the following arrow presses would have no target until the user re-opened
    # it. The binding itself is still fully demonstrated by maximize -> bottom half -> maximize.
    steps = [
        ("snap up: maximize", VK_UP, 1.45),
        ("snap down: bottom half", VK_DOWN, 1.45),
        ("snap up: maximize again", VK_UP, 1.55),
        ("snap left: left half", VK_LEFT, 1.35),
        ("snap right: right half", VK_RIGHT, 1.65),
    ]
    for label, code, pause in steps:
        log(label)
        option_press(code)
        time.sleep(pause)

    # Quick actions from the settings screenshot, except lock screen.
    quick_steps = [
        ("open system settings", VK_I, 2.1),
        ("open maximized Finder", VK_E, 2.25),
        ("show desktop", VK_D, 2.8),
        ("show desktop again: restore windows", VK_D, 2.0),
    ]
    for label, code, pause in quick_steps:
        log(label)
        option_press(code)
        if code == VK_E and finder_before_file and finder_demo_folder:
            steer_new_finder_window(finder_before_file, finder_demo_folder)
        time.sleep(pause)

    log("locate pointer")
    # Put the pointer somewhere clearly visible, then keep it perfectly still: the locator overlay
    # is designed to disappear on the next movement.
    mouse_move(735, 500)
    time.sleep(0.7)
    double_control()
    time.sleep(1.35)
    # Let the locator ring stay readable for a beat, then cancel it the way a user does: moving the
    # pointer. Leave enough tail for the fade-out to finish before the recording ends.
    mouse_move(760, 520)
    time.sleep(1.25)
    log("done")


if __name__ == "__main__":
    main()
