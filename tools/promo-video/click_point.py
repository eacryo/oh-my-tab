#!/usr/bin/env python3
"""Post one real left-click at a screen point (CGEvent, HID system source)."""
import ctypes
import sys
import time

if len(sys.argv) != 3:
    raise SystemExit("usage: click_point.py <x> <y>")

x, y = float(sys.argv[1]), float(sys.argv[2])
cg = ctypes.CDLL("/System/Library/Frameworks/CoreGraphics.framework/CoreGraphics")
cf = ctypes.CDLL("/System/Library/Frameworks/CoreFoundation.framework/CoreFoundation")
cg.CGEventSourceCreate.restype = ctypes.c_void_p
cg.CGEventSourceCreate.argtypes = [ctypes.c_int32]
cg.CGEventCreateMouseEvent.restype = ctypes.c_void_p
cg.CGEventCreateMouseEvent.argtypes = [ctypes.c_void_p, ctypes.c_uint32, ctypes.c_double, ctypes.c_double, ctypes.c_uint32]
cg.CGEventPost.argtypes = [ctypes.c_uint32, ctypes.c_void_p]
cf.CFRelease.argtypes = [ctypes.c_void_p]
src = cg.CGEventSourceCreate(1)  # hidSystemState
for event_type in (1, 2):  # leftMouseDown, leftMouseUp
    event = cg.CGEventCreateMouseEvent(src, event_type, x, y, 0)
    cg.CGEventPost(0, event)  # HID event tap
    cf.CFRelease(event)
    time.sleep(0.05)
