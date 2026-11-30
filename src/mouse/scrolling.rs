//! Scroll modes: Default (passthrough + optional reverse), Line (fixed line count), or Smooth.
//!
//! Direction semantics: a physical wheel's delta reaches the HID-level tap already carrying the
//! system's natural-scroll flip, and events this module posts are not flipped again by the system.
//! Direction handling therefore only needs the user's reverse toggle (see should_flip), matching
//! LinearMouse -- the physical path reads no natural-scroll setting.
//!
//! An injecting process is the one exception. A software KVM's virtual pointer POSTS its scroll
//! events, so they never pass the HID system's flip and arrive with the opposite sign from a
//! physical wheel whenever natural scrolling is on (measured on macOS 27: a wheel event posted at
//! kCGHIDEventTap with delta +3 reaches a HID tap as +3). `normalize_injected` puts that stream back
//! into the tap's convention, so one profile means the same direction for both sources. Only an
//! injector whose convention is evidenced is corrected -- see the function's own note.

use std::sync::atomic::{AtomicBool, Ordering};

use crate::ffi::{
    kCFPreferencesAnyApplication, kCFPreferencesAnyHost, kCFPreferencesCurrentUser, make_nsstring,
    release_obj, CFBooleanGetTypeID, CFBooleanGetValue, CFGetTypeID, CFPreferencesCopyValue,
    CFRelease,
};

/// Whether to flip the scroll delta: directly the user's reverse toggle.
/// A tap delta already carries the system natural-scroll flip and the events this module posts
/// aren't flipped again, so:
/// - reverse off -> no flip (passthrough, including natural scrolling)
/// - reverse on  -> flip (reversed relative to the system)
pub(crate) fn should_flip(user_reverse: bool) -> bool {
    user_reverse
}

/// Bring a delta produced by an injecting process into the convention the tap sees for a physical
/// device: a posted event bypasses the HID system, so with natural scrolling on the same gesture
/// arrives negated. `compensate` is true only when both halves are known -- the source forwards the
/// remote direction unchanged, and the system flips physical wheels; otherwise this is the identity.
///
/// RustDesk is the source with evidence for the first half (with natural scrolling on, its stream
/// landed on the native side of the toggle, as reported for the virtual mouse). An injector that
/// pre-applied this Mac's preference would be normalized twice, and nothing on the event tells the
/// two apart, so an unknown injector keeps the pre-correction behaviour.
/// Whether an injected delta needs the HID-convention correction: only when the source is known to
/// forward the remote direction unchanged AND the system flips physical wheels. Either half missing
/// leaves the stream alone, which is the pre-correction behaviour.
pub(crate) fn compensate_injected(source_forwards_raw: bool, natural_scroll: bool) -> bool {
    source_forwards_raw && natural_scroll
}

pub(crate) fn normalize_injected(dy: i64, dx: i64, compensate: bool) -> (i64, i64) {
    if compensate {
        (-dy, -dx)
    } else {
        (dy, dx)
    }
}

/// Whether the system-wide "natural scrolling" preference is on. A plain atomic read: the value is
/// refreshed off the tap thread by `refresh_natural_scroll`, so a HID callback never makes a
/// CoreFoundation call. A missing key means on, which is macOS's own default.
pub(crate) fn natural_scroll_enabled() -> bool {
    NATURAL_SCROLL_ENABLED.load(Ordering::Relaxed)
}

/// Re-read the system preference into the atomic `natural_scroll_enabled` reads. Called from the
/// permission supervisor's loop and once when the mouse tap starts -- both outside the callback.
///
/// Measured: a `defaults write -g` from another process is visible to the next
/// `CFPreferencesCopyValue` in a running process, so polling does observe a System Settings change;
/// the poll interval, not a stale cache, is what bounds the delay.
pub(crate) fn refresh_natural_scroll() {
    NATURAL_SCROLL_ENABLED.store(read_natural_scroll_pref(), Ordering::Relaxed);
}

static NATURAL_SCROLL_ENABLED: AtomicBool = AtomicBool::new(true);

fn read_natural_scroll_pref() -> bool {
    unsafe {
        let key = make_nsstring("com.apple.swipescrolldirection");
        // The global domain: `CopyAppValue` only promises the current application's domain, so the
        // documented (domain, user, host) triple is what reaches .GlobalPreferences.
        let value = CFPreferencesCopyValue(
            key as *const std::ffi::c_void,
            kCFPreferencesAnyApplication,
            kCFPreferencesCurrentUser,
            kCFPreferencesAnyHost,
        );
        release_obj(key);
        if value.is_null() {
            return true;
        }
        let enabled = CFGetTypeID(value) == CFBooleanGetTypeID() && CFBooleanGetValue(value);
        CFRelease(value);
        enabled
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) enum ScrollMode {
    Default,
    Line,
    Smooth,
}

impl ScrollMode {
    pub(crate) fn from_str(s: &str) -> Self {
        match s {
            "line" => Self::Line,
            "smooth" => Self::Smooth,
            _ => Self::Default,
        }
    }

    #[allow(dead_code)]
    pub(crate) fn as_str(&self) -> &'static str {
        match self {
            Self::Default => "default",
            Self::Line => "line",
            Self::Smooth => "smooth",
        }
    }

    #[allow(dead_code)]
    pub(crate) fn current() -> Self {
        // Legacy path (no device context): resolve with the "All Mice" profile.
        let r = crate::mouse::resolve::resolve(None);
        r.scroll_mode
    }

    #[allow(dead_code)]
    pub(crate) fn all_labels() -> &'static [&'static str] {
        &["default", "line", "smooth"]
    }
}

/// Compute the scroll delta to post from the resolved config.
/// Handles reversal + line-mode normalization.
pub(crate) fn compute_delta(
    dy: i64,
    dx: i64,
    r: &crate::mouse::resolve::ResolvedMouse,
) -> (i32, i32) {
    let mode = r.scroll_mode;
    let flip = should_flip(r.reverse_scroll);

    let (mut ndy, mut ndx) = match mode {
        ScrollMode::Default | ScrollMode::Smooth => (dy as i32, dx as i32),
        ScrollMode::Line => {
            let line_count = r.line_count.clamp(1, 10) as i64;
            let sign_y = if dy != 0 { dy.signum() } else { 0 };
            let sign_x = if dx != 0 { dx.signum() } else { 0 };
            ((sign_y * line_count) as i32, (sign_x * line_count) as i32)
        }
    };

    if flip {
        ndy = -ndy;
        ndx = -ndx;
    }

    (ndy, ndx)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mouse::resolve::ResolvedMouse;

    #[test]
    fn flip_equals_user_reverse() {
        // Flip off -> pass the system direction through (including natural scrolling).
        assert!(!should_flip(false));
        // Flip on -> invert relative to the system.
        assert!(should_flip(true));
    }

    #[test]
    fn injected_deltas_are_normalized_to_the_tap_convention() {
        // Compensating: the HID system flips a physical wheel but not a posted event, so the
        // injected stream is negated to reach the same convention.
        assert_eq!(normalize_injected(3, -2, true), (-3, 2));
        // Not compensating: passed through unchanged.
        assert_eq!(normalize_injected(3, -2, false), (3, -2));
        // Zero stays zero either way.
        assert_eq!(normalize_injected(0, 0, true), (0, 0));
        assert_eq!(normalize_injected(0, 0, false), (0, 0));
    }

    #[test]
    fn compensation_needs_both_the_source_convention_and_the_system_flip() {
        // The evidenced source with natural scrolling on: corrected.
        assert!(compensate_injected(true, true));
        // Natural scrolling off: a posted delta is already in the tap's convention.
        assert!(!compensate_injected(true, false));
        // An injector whose convention is unknown keeps the pre-correction behaviour, whatever the
        // system setting.
        assert!(!compensate_injected(false, true));
        assert!(!compensate_injected(false, false));
    }

    #[test]
    fn normalization_then_reverse_matches_a_physical_wheel() {
        // One gesture, two sources, the same profile: the results must agree. A physical wheel
        // tick arrives already flipped (-3); the injected copy arrives posted (+3).
        let physical = compute_delta(-3, 0, &resolved(ScrollMode::Default, false, 3));
        let (dy, dx) = normalize_injected(3, 0, true);
        let injected = compute_delta(dy, dx, &resolved(ScrollMode::Default, false, 3));
        assert_eq!(physical, injected);
        // And with reverse on both still agree, in the other direction.
        let physical = compute_delta(-3, 0, &resolved(ScrollMode::Default, true, 3));
        let (dy, dx) = normalize_injected(3, 0, true);
        let injected = compute_delta(dy, dx, &resolved(ScrollMode::Default, true, 3));
        assert_eq!(physical, injected);
    }

    fn resolved(mode: ScrollMode, reverse: bool, line_count: u32) -> ResolvedMouse {
        ResolvedMouse {
            reverse_scroll: reverse,
            scroll_mode: mode,
            line_count,
            disable_acceleration: false,
            acceleration: None,
            button_mappings: std::collections::HashMap::new(),
            button_mappings_enabled: true,
            smooth_scrolling: crate::mouse::smooth::presets::SmoothSettings::default(),
        }
    }

    #[test]
    fn default_mode_passes_delta_through() {
        // Passthrough mode: delta returned verbatim (direction handled by reverse).
        let r = resolved(ScrollMode::Default, false, 3);
        assert_eq!(compute_delta(10, -5, &r), (10, -5));
        assert_eq!(compute_delta(0, 0, &r), (0, 0));
    }

    #[test]
    fn default_mode_with_reverse_flips_both_axes() {
        let r = resolved(ScrollMode::Default, true, 3);
        assert_eq!(compute_delta(10, -5, &r), (-10, 5));
    }

    #[test]
    fn line_mode_normalizes_by_sign() {
        // Line mode: any magnitude normalizes to ±line_count; zero stays zero.
        let r = resolved(ScrollMode::Line, false, 3);
        assert_eq!(compute_delta(1000, -1, &r), (3, -3));
        assert_eq!(compute_delta(0, 0, &r), (0, 0));
    }

    #[test]
    fn line_mode_line_count_is_clamped() {
        // Line count clamps to 1..=10 (validated at the config layer; belt-and-braces here).
        let r = resolved(ScrollMode::Line, false, 0);
        assert_eq!(compute_delta(5, 0, &r), (1, 0));
        let r = resolved(ScrollMode::Line, false, 99);
        assert_eq!(compute_delta(5, 0, &r), (10, 0));
    }

    #[test]
    fn line_mode_with_reverse_flips_signs() {
        let r = resolved(ScrollMode::Line, true, 4);
        assert_eq!(compute_delta(100, 200, &r), (-4, -4));
    }

    #[test]
    fn scroll_mode_from_str_falls_back_to_default() {
        // Unknown strings fall back to Default (shouldn't happen after config validation).
        assert_eq!(ScrollMode::from_str("line"), ScrollMode::Line);
        assert_eq!(ScrollMode::from_str("smooth"), ScrollMode::Smooth);
        assert_eq!(ScrollMode::from_str("default"), ScrollMode::Default);
        assert_eq!(ScrollMode::from_str("turbo"), ScrollMode::Default);
        assert_eq!(ScrollMode::from_str(""), ScrollMode::Default);
        assert_eq!(ScrollMode::as_str(&ScrollMode::Line), "line");
        assert_eq!(ScrollMode::as_str(&ScrollMode::Smooth), "smooth");
        assert_eq!(ScrollMode::as_str(&ScrollMode::Default), "default");
    }
}
