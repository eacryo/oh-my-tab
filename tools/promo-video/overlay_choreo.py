#!/usr/bin/env python3
"""Real-input choreography for the overlay promo scene.

Injects genuine CGEvent key sequences (cmd held down, tab taps, arrows, release) so both the
switcher and the keystroke display react exactly as they do to a human. The mouse-click segment
reads the app's own --e2e-state snapshot for live card geometry instead of guessing pixels.

usage: overlay_choreo.py <e2e-state.json> <app-pid>
"""
import ctypes, json, sys, time

cg = ctypes.CDLL("/System/Library/Frameworks/CoreGraphics.framework/CoreGraphics")
cg.CGEventCreateKeyboardEvent.restype = ctypes.c_void_p
cg.CGEventCreateKeyboardEvent.argtypes = [ctypes.c_void_p, ctypes.c_uint16, ctypes.c_bool]
cg.CGEventCreateMouseEvent.restype = ctypes.c_void_p
cg.CGEventCreateMouseEvent.argtypes = [ctypes.c_void_p, ctypes.c_uint32, ctypes.c_double, ctypes.c_double, ctypes.c_uint32]
cg.CGEventCreateScrollWheelEvent.restype = ctypes.c_void_p
cg.CGEventSetFlags.argtypes = [ctypes.c_void_p, ctypes.c_uint64]
cg.CGEventSetIntegerValueField.argtypes = [ctypes.c_void_p, ctypes.c_int32, ctypes.c_int64]
cg.CGEventPost.argtypes = [ctypes.c_uint32, ctypes.c_void_p]
cg.CGEventSourceCreate.restype = ctypes.c_void_p
cg.CGEventSourceCreate.argtypes = [ctypes.c_int32]
cf = ctypes.CDLL("/System/Library/Frameworks/CoreFoundation.framework/CoreFoundation")
cf.CFRelease.argtypes = [ctypes.c_void_p]

FLAG_SHIFT = 0x20000
FLAG_COMMAND = 0x100000
VK_TAB, VK_CMD, VK_SHIFT = 48, 55, 56
VK_LEFT, VK_RIGHT, VK_DOWN, VK_UP = 123, 124, 125, 126
HID = 0
SRC = cg.CGEventSourceCreate(1)  # hidSystemState

def post(ev):
    cg.CGEventPost(HID, ev)
    cf.CFRelease(ev)

def key(code, down, flags):
    ev = cg.CGEventCreateKeyboardEvent(SRC, code, down)
    cg.CGEventSetFlags(ev, flags)
    post(ev)

def mouse(event_type, x, y):
    ev = cg.CGEventCreateMouseEvent(SRC, event_type, x, y, 0)
    post(ev)

def tap_key(code, flags, pause=0.05):
    key(code, True, flags); time.sleep(0.03); key(code, False, flags); time.sleep(pause)

def log(msg):
    print(f"[choreo] {msg}", flush=True)

def wait(sec):
    time.sleep(sec)

def cmd_tab_sequence(taps, backward=False, step_pause=0.75, hold_after=1.0):
    """Hold cmd (and shift), tap tab `taps` times, hold, release. Returns nothing."""
    mods = FLAG_COMMAND | (FLAG_SHIFT if backward else 0)
    key(VK_CMD, True, FLAG_COMMAND)
    if backward:
        key(VK_SHIFT, True, mods)
    time.sleep(0.25)
    for _ in range(taps):
        tap_key(VK_TAB, mods, pause=step_pause - 0.08)
    wait(hold_after)
    if backward:
        key(VK_SHIFT, False, FLAG_COMMAND)
        time.sleep(0.05)
    key(VK_CMD, False, 0)

def cmd_arrow_sequence(arrows, step_pause=0.65):
    """Hold cmd, open with one tab, then navigate with arrow keys, release."""
    key(VK_CMD, True, FLAG_COMMAND)
    time.sleep(0.25)
    tap_key(VK_TAB, FLAG_COMMAND, pause=0.7)
    for code in arrows:
        tap_key(code, FLAG_COMMAND, pause=step_pause - 0.08)
    wait(0.9)
    key(VK_CMD, False, 0)

def read_panel(state_file, pid):
    """The overlay panel rect (top-left origin points) when visible, from the app's own snapshot."""
    try:
        with open(state_file) as fh:
            snap = json.load(fh)
    except (FileNotFoundError, json.JSONDecodeError):
        return None
    if snap.get("pid") != pid:
        return None
    panel = snap.get("switcher_panel")
    if panel and panel.get("visible"):
        return panel
    return None

def wait_panel(state_file, pid, timeout=4.0):
    deadline = time.time() + timeout
    while time.time() < deadline:
        panel = read_panel(state_file, pid)
        if panel:
            return panel
        time.sleep(0.1)
    return None

def mouse_click_segment(state_file, pid):
    """Open the switcher, keep cmd held, move to a card, click it."""
    key(VK_CMD, True, FLAG_COMMAND)
    time.sleep(0.25)
    tap_key(VK_TAB, FLAG_COMMAND, pause=0.6)
    panel = wait_panel(state_file, pid)
    if not panel:
        log("no visible panel in e2e state; releasing")
        key(VK_CMD, False, 0)
        return
    # Aim left of center: the card row is centered in the panel, so this lands on a card that is
    # not the selected middle one, and the click visibly changes the selection. The cards fill
    # the panel above the footer, so 45% height is card area rather than caption.
    x = panel["x"] + panel["w"] * 0.32
    y = panel["y"] + panel["h"] * 0.45
    log(f"clicking card at {x:.0f},{y:.0f}")
    mouse(5, x, y)  # mouseMoved — hover selection is visible before the click
    time.sleep(1.1)
    mouse(1, x, y)  # leftMouseDown
    time.sleep(0.09)
    mouse(2, x, y)  # leftMouseUp
    time.sleep(0.4)
    key(VK_CMD, False, 0)

def main():
    state_file, pid = sys.argv[1], int(sys.argv[2])
    log("settling")
    wait(2.0)

    log("segment 1: cmd+tab forward x3")
    cmd_tab_sequence(3, backward=False)
    wait(2.2)

    log("segment 2: cmd+shift+tab backward x2")
    cmd_tab_sequence(2, backward=True)
    wait(2.2)

    log("segment 3: cmd+tab then arrow keys")
    cmd_arrow_sequence([VK_RIGHT, VK_RIGHT, VK_LEFT, VK_DOWN])
    wait(2.2)

    log("segment 4: mouse click on a card")
    mouse_click_segment(state_file, pid)
    wait(2.0)
    log("done")

if __name__ == "__main__":
    main()
