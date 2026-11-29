//! Cmd+Tab keyboard/release callbacks and the first-summon state machine.

use super::*;
use crate::callback_guard;

/// First-frame single-shot show: pick the initial selection over the (refreshed) window list and
/// pop the overlay. Called by apply_window_refresh when it consumes pending_first_show so the
/// render is single-shot — the shown order is already the final one, no "stale then reorder" jump.
pub(crate) fn show_first_summon(backward: bool) {
    prepare_first_summon_state(backward);
    let t_show = Instant::now();
    show_overlay();
    // TIMING-DEBUG end to end: tap callback -> collection done -> show_overlay.
    log_debug!("[overlay] summon e2e={}ms", t_show.elapsed().as_millis());
}

/// Prepare the first summon selection without deciding whether the panel should be displayed.
fn prepare_first_summon_state(backward: bool) {
    cancel_scheduled_order_out();
    with_tab_state(|state_opt| {
        let state = state_opt.as_mut().unwrap();
        state.visible = true;
        crate::mouse::gesture::session_state::set_switcher_visible(true);
        let (_, frontmost_pid) = frontmost_app_info();
        let frontmost_pid = (frontmost_pid > 0).then_some(frontmost_pid);
        let focus_key = state
            .focus_key
            .filter(|(pid, _)| frontmost_pid == Some(*pid));
        state.selected = prepare_first_summon(
            &mut state.windows,
            &mut state.mru,
            backward,
            frontmost_pid,
            focus_key,
            Instant::now(),
        );
        // Snapshot the window keys present at summon time: refreshes after the overlay opens can only tell
        // which windows were already there when it appeared.
        state.summon_keys = Some(state.windows.iter().map(|w| (w.pid, w.window_id)).collect());
        // First-frame default selection: pinned to the target window chosen at summon, so a refresh cannot
        // re-pick it just because the MRU order moved.
        state.user_picked = false;
        state.selected_target_key = state
            .windows
            .get(state.selected)
            .map(|w| (w.pid, w.window_id));
        log_debug!(
            "[overlay] first summon: frontmost_pid={:?} focus_key={:?} selected={} windows={}",
            frontmost_pid,
            focus_key,
            state.selected,
            state.windows.len()
        );
    });
    reset_thumbnail_state();
    // One borrow for the whole pointer reset (hover levels, drag, the "pointer has moved" gate,
    // navigation anchor); no AppKit call happens between these fields.
    reset_pointer_view_state();
    *HOVER_TICK_POS.lock().unwrap() = None;
}

/// Commit a first summon whose Cmd release arrived before the first frame was ready.
/// The target selection is prepared, but the overlay is never ordered on screen.
pub(crate) fn commit_first_summon(backward: bool) {
    prepare_first_summon_state(backward);
    commit_selected_window(false);
}

/// Development helper (`--show-overlay`): summon the switcher and leave it standing for an A2
/// gesture. It follows the same refresh-then-show path as the first hotkey press (so real windows
/// are collected), but a normal launch can never reach it.
pub(crate) fn show_overlay_for_development() {
    crate::debug_assert_main_thread();
    crate::performance::begin_switcher_activity();
    request_window_refresh();
    with_tab_state(|state_opt| {
        let state = state_opt.as_mut().unwrap();
        state.visible = false;
        state.pending_first_show = true;
        state.pending_first_backward = false;
        state.pending_first_release = false;
    });
    schedule_first_summon_timeout();
}

/// Horizontal navigation for an already-visible switcher. Unlike `step_switcher`, this semantic
/// entry never interprets the request as a first hotkey press: it reports false when there is no
/// visible session to navigate.
pub(crate) fn step_visible_switcher(backward: bool) -> bool {
    crate::debug_assert_main_thread();
    let can_step = with_tab_state(|state_opt| {
        state_opt.as_ref().is_some_and(|state| {
            state.visible && !state.pending_first_show && !state.windows.is_empty()
        })
    });
    if !can_step {
        return false;
    }
    // The main thread cannot re-enter between the check and this call, so `step_switcher` takes
    // its repeated-Tab branch rather than the first-summon branch.
    step_switcher(backward);
    true
}

pub(crate) fn step_switcher(backward: bool) {
    let (pending, first_show) = with_tab_state(|state_opt| {
        let state = state_opt.as_ref().unwrap();
        (
            state.pending_first_show,
            !state.visible && !state.pending_first_show,
        )
    });

    if pending {
        // The first snapshot is still being collected: the overlay isn't shown yet, so another Tab
        // can't be positioned over the stale list — ignore it; let the user continue once the
        // single-shot show lands.
        log_debug!("[overlay] re-Tab during pending first show ignored");
        return;
    }

    if first_show {
        // First frame: don't show the stale startup snapshot first. Kick off a background refresh
        // and mark pending_first_show; apply_window_refresh consumes it and shows once the first
        // snapshot is ready (single-shot render). NB: the refresh must be kicked off AFTER dropping
        // TAB_STATE, otherwise request_window_refresh re-locks it and deadlocks the main thread.
        crate::performance::begin_switcher_activity();
        request_window_refresh();
        with_tab_state(|state_opt| {
            let state = state_opt.as_mut().unwrap();
            state.visible = false;
            state.pending_first_show = true;
            state.pending_first_backward = backward;
            state.pending_first_release = false;
        });
        schedule_first_summon_timeout();
        // TIMING-DEBUG end to end: tap callback -> collection done -> show_first_summon.
        log_debug!("[overlay] first summon pending (awaiting snapshot)");
    } else {
        // User-initiated navigation (repeated Tab): the pick is no longer the first-frame default;
        // mark user_picked and pin to the current target.
        with_tab_state(|state_opt| {
            let state = state_opt.as_mut().unwrap();
            state.selected = horizontal_nav_index(state.selected, state.windows.len(), backward);
            mark_user_picked(state);
        });
        reset_thumbnail_nav_anchor();
        refresh_after_selection_change(true);
        // A2 E2E: a selection change is otherwise invisible to a script until the release commits
        // it, so a held-Tab scenario could not assert that the steps advanced and wrapped.
        crate::e2e_state::record("selection");
    }
}

const FIRST_SUMMON_FALLBACK_DELAY: f64 = 0.12;

/// Give a slow AX refresh a short deadline so the switcher can still respond to a held/released
/// Cmd using the last coherent snapshot. A later refresh result reconciles the visible list.
fn schedule_first_summon_timeout() {
    unsafe {
        let Some(controller) = *crate::CONTROLLER.lock().unwrap() else {
            return;
        };
        // A refresh that completes before the deadline clears `pending_first_show` but cannot
        // cancel this request, so a timer left over from an earlier summon could fire during the
        // next one and consume its pending state early. Cancel it before scheduling.
        let _: () = msg_send![
            class!(NSObject),
            cancelPreviousPerformRequestsWithTarget: controller.0,
            selector: sel!(handleFirstSummonTimeout:),
            object: std::ptr::null::<AnyObject>()
        ];
        let _: () = msg_send![
            controller.0,
            performSelector: sel!(handleFirstSummonTimeout:),
            withObject: std::ptr::null::<AnyObject>(),
            afterDelay: FIRST_SUMMON_FALLBACK_DELAY
        ];
    }
}

/// Main-thread deadline for a first summon. The callback is harmless when the real snapshot has
/// already arrived because apply_window_refresh clears pending_first_show first.
pub(crate) extern "C" fn on_first_summon_timeout(_self: *mut c_void, _cmd: Sel, _arg: *mut c_void) {
    callback_guard::void("on_first_summon_timeout", || {
        let request = with_tab_state(|state_opt| {
            let state = state_opt.as_mut()?;
            if !state.pending_first_show {
                return None;
            }
            state.pending_first_show = false;
            let backward = state.pending_first_backward;
            let release_pending = state.pending_first_release;
            state.pending_first_release = false;
            Some((backward, release_pending))
        });

        if let Some((backward, release_pending)) = request {
            log_debug!(
                "[overlay] first summon deadline reached (release_pending={})",
                release_pending
            );
            if release_pending {
                commit_first_summon(backward);
            } else {
                show_first_summon(backward);
            }
        }
    });
}

/// User actively changed the selection (nav/click/hover): mark user_picked and pin to the newly
/// selected window key. Subsequent refreshes restore the pick to that target instead of drifting
/// with a reorder. Caller must already hold TAB_STATE.
pub(super) fn mark_user_picked(state: &mut AppState) {
    state.user_picked = true;
    state.selected_target_key = state
        .windows
        .get(state.selected)
        .map(|w| (w.pid, w.window_id));
}

pub(crate) extern "C" fn on_cmd_tab_pressed(_self: *mut c_void, _cmd: Sel, _arg: *mut c_void) {
    callback_guard::void("on_cmd_tab_pressed", || {
        step_switcher(false);
    });
}

pub(crate) extern "C" fn on_cmd_shift_tab_pressed(
    _self: *mut c_void,
    _cmd: Sel,
    _arg: *mut c_void,
) {
    callback_guard::void("on_cmd_shift_tab_pressed", || {
        step_switcher(true);
    });
}

/// Move clip bounds when selection leaves the viewport; both layouts share this path and never
/// rebuild the card tree.
fn refresh_after_selection_change(backfill_icons: bool) {
    let selected = with_tab_state(|state| state.as_ref().map(|state| state.selected));
    // Let the viewport decide; `ensure_thumbnail_selection_visible` is a no-op when it already shows
    // the selection's row. It must not be gated on `THUMB_VISIBLE_RANGE`: that is the *rendered*
    // range, and the scrolling viewport renders one row past its bottom edge as the scroll teaser, so
    // a selection in that row was inside the rendered range and never scrolled -- left drawn under the
    // status footer, its selection ring cut off by the viewport's edge (the reported defect).
    // `navigate_thumbnail_vertical` (Up/Down) already always asks; horizontal navigation, the primary
    // key, silently did not.
    if let Some(index) = selected {
        if ensure_thumbnail_selection_visible(index) {
            apply_thumbnail_scroll_offset();
        }
    }
    refresh_highlight();
    // A navigation callback is an independent entry: one snapshot for this reaction.
    update_status_label(&crate::theme::ThemeInput::current());
    if backfill_icons {
        extract_uncached_icons();
    }
}

/// Collect (index, x, y, width) for every card from the live container subviews
/// (actual frames; the status-bar labels are skipped).
unsafe fn collect_card_rects() -> Vec<(usize, f64, f64, f64)> {
    let document = match card_document() {
        Some(document) => document,
        None => return Vec::new(),
    };
    let mut out: Vec<(usize, f64, f64, f64)> = Vec::new();
    for sv in card_views(document) {
        let Some(idx) = get_card_index(sv) else {
            continue;
        };
        let f: NSRect = msg_send![sv, frame];
        out.push((idx, f.origin.x, f.origin.y, f.size.width));
    }
    out
}

/// Geometry-aware vertical navigation (pure, unit-testable): jump to the card in
/// the adjacent row whose horizontal center is closest to a stable anchor.
/// Flow rows hold different card counts, so a fixed step misaligns or runs off
/// the end. None = no adjacent row in that direction (edge = no-op semantics).
/// Rows cluster by y with a 1pt epsilon (same-row cards share y exactly; the
/// epsilon only guards float drift).
pub(super) fn vertical_nav_index(
    rects: &[(usize, f64, f64, f64)],
    current: usize,
    up: bool,
    anchor_x: f64,
) -> Option<usize> {
    const ROW_EPS: f64 = 1.0;
    let (_, _, cy, _) = rects.iter().find(|(i, ..)| *i == current)?;
    let cur_y = cy;

    // The adjacent row: nearest y in the requested direction.
    let mut best_row_y: Option<f64> = None;
    for (_, _, y, _) in rects {
        let dy = y - cur_y;
        let in_direction = if up { dy > ROW_EPS } else { dy < -ROW_EPS };
        if !in_direction {
            continue;
        }
        best_row_y = Some(match best_row_y {
            Some(by) if up => by.min(*y),
            Some(by) => by.max(*y),
            None => *y,
        });
    }
    let target_y = best_row_y?;

    // Within the target row, pick the closest horizontal center (ties -> first).
    rects
        .iter()
        .filter(|(_, _, y, _)| (y - target_y).abs() <= ROW_EPS)
        .min_by(|a, b| {
            let da = ((a.1 + a.3 / 2.0) - anchor_x).abs();
            let db = ((b.1 + b.3 / 2.0) - anchor_x).abs();
            da.partial_cmp(&db).unwrap_or(std::cmp::Ordering::Equal)
        })
        .map(|(i, ..)| *i)
}

fn card_center_x(rects: &[(usize, f64, f64, f64)], index: usize) -> Option<f64> {
    rects
        .iter()
        .find(|(i, ..)| *i == index)
        .map(|(_, x, _, width)| x + width / 2.0)
}

#[cfg(test)]
pub(super) fn edge_row_nav_index(
    rects: &[(usize, f64, f64, f64)],
    top: bool,
    anchor_x: f64,
) -> Option<usize> {
    const ROW_EPS: f64 = 1.0;
    let target_y =
        rects
            .iter()
            .map(|(_, _, y, _)| *y)
            .reduce(|a, b| if top { a.max(b) } else { a.min(b) })?;
    rects
        .iter()
        .filter(|(_, _, y, _)| (y - target_y).abs() <= ROW_EPS)
        .min_by(|a, b| {
            let da = ((a.1 + a.3 / 2.0) - anchor_x).abs();
            let db = ((b.1 + b.3 / 2.0) - anchor_x).abs();
            da.partial_cmp(&db).unwrap_or(std::cmp::Ordering::Equal)
        })
        .map(|(index, ..)| *index)
}

/// Vertical navigation for both layouts uses the complete document and a stable horizontal
/// anchor; crossing the viewport only moves clip bounds.
unsafe fn navigate_thumbnail_vertical(rects: &[(usize, f64, f64, f64)], up: bool) -> bool {
    let selected = with_tab_state(|state_opt| {
        let state = state_opt.as_mut()?;
        if !state.visible || state.windows.is_empty() {
            return None;
        }
        let current_center = card_center_x(rects, state.selected)?;
        let anchor_x = *state
            .layout
            .hover
            .nav_anchor_x
            .get_or_insert(current_center);
        let index = vertical_nav_index(rects, state.selected, up, anchor_x)?;
        state.selected = index;
        mark_user_picked(state);
        Some(index)
    });
    let Some(index) = selected else {
        return false;
    };
    if ensure_thumbnail_selection_visible(index) {
        apply_thumbnail_scroll_offset();
    }
    refresh_highlight();
    // A key callback is an independent entry: one snapshot for this reaction.
    update_status_label(&crate::theme::ThemeInput::current());
    true
}

/// Vertical navigation for an already-visible switcher. Returns false when there is no visible
/// session to navigate, or when the current row has no adjacent row in that direction (the same
/// edge no-op as the keyboard path).
pub(crate) unsafe fn navigate_visible_switcher_vertical(up: bool) -> bool {
    crate::debug_assert_main_thread();
    // The same guard as step_visible_switcher: a session whose first snapshot is still pending
    // is not navigable in any direction, or an overlay.up right after overlay.open would walk a
    // window list the user never saw.
    let can_navigate = with_tab_state(|state_opt| {
        state_opt.as_ref().is_some_and(|state| {
            state.visible && !state.pending_first_show && !state.windows.is_empty()
        })
    });
    if !can_navigate {
        return false;
    }
    unsafe {
        let rects = collect_card_rects();
        navigate_thumbnail_vertical(&rects, up)
    }
}

// The local layer_set_shadow_color copy is removed: it is line-for-line identical to
// ffi::layer_set_shadow_color, which cancel.rs now resolves to via use super::* -> ffi.

/// Set 2D translation through CALayer's KVC sub-key, avoiding CATransform3D in objc2's
/// runtime-checked `msg_send!`. Transforming the parent carries its background, border,
/// shadow, and all subviews without changing the NSView frame, so navigation geometry and
/// in-place card rebuilding retain a stable baseline.
pub(super) unsafe fn layer_set_translation_y(layer: *mut AnyObject, y: f64) {
    let value: *mut AnyObject = msg_send![class!(NSNumber), numberWithDouble: y];
    let key = make_nsstring("transform.translation.y");
    let _: () = msg_send![layer, setValue: value, forKeyPath: key];
    CFRelease(key as *const c_void);
}

pub(crate) extern "C" fn container_key_down(_self: *mut c_void, _cmd: Sel, event: *mut c_void) {
    callback_guard::void("container_key_down", || {
        unsafe {
            let key_code: u16 = msg_send![event as *mut AnyObject, keyCode];
            let modifier_flags: u64 = msg_send![event as *mut AnyObject, modifierFlags];
            let shift_pressed = modifier_flags & NSEVENT_MODIFIER_FLAG_SHIFT != 0;
            // Collect navigation frames before borrowing runtime; reentrant AppKit calls happen
            // only after the state borrow has been released.
            let nav_rects = collect_card_rects();
            enum KeyAction {
                None,
                RefreshSelection,
                Vertical(bool),
                Close(usize),
                Activate {
                    pid: i32,
                    cgwid: u32,
                    minimized: bool,
                    on_other_desktop: bool,
                },
                Hide,
            }
            let action = with_tab_state(|state_opt| {
                let state = state_opt.as_mut().unwrap();
                if !state.visible {
                    return KeyAction::None;
                }
                match key_code {
                    KEY_TAB | KEY_RIGHT | KEY_LEFT if !state.windows.is_empty() => {
                        let backward =
                            key_code == KEY_LEFT || (key_code == KEY_TAB && shift_pressed);
                        state.selected =
                            horizontal_nav_index(state.selected, state.windows.len(), backward);
                        mark_user_picked(state);
                        KeyAction::RefreshSelection
                    }
                    KEY_UP if !state.windows.is_empty() => KeyAction::Vertical(true),
                    KEY_DOWN if !state.windows.is_empty() => KeyAction::Vertical(false),
                    KEY_DELETE if !state.windows.is_empty() => KeyAction::Close(state.selected),
                    KEY_RETURN => {
                        if let Some(w) = state.windows.get(state.selected) {
                            let action = KeyAction::Activate {
                                pid: w.pid,
                                cgwid: w.window_id,
                                minimized: w.minimized,
                                on_other_desktop: w.on_other_desktop,
                            };
                            state.focus_key = Some((w.pid, w.window_id));
                            bump_window_mru(&mut state.mru, w.pid, w.window_id);
                            state.visible = false;
                            action
                        } else {
                            state.visible = false;
                            KeyAction::Hide
                        }
                    }
                    KEY_ESCAPE => {
                        state.visible = false;
                        KeyAction::Hide
                    }
                    _ => KeyAction::None,
                }
            });
            match action {
                KeyAction::RefreshSelection => {
                    reset_thumbnail_nav_anchor();
                    refresh_after_selection_change(false);
                }
                KeyAction::Vertical(up) => {
                    navigate_thumbnail_vertical(&nav_rects, up);
                }
                KeyAction::Close(idx) => {
                    // Backspace: close the selected card's window; the overlay stays open.
                    let card = card_document().and_then(|document| {
                        card_views(document)
                            .into_iter()
                            .find(|card| get_card_index(*card) == Some(idx))
                    });
                    if let Some(card) = card {
                        begin_close_window_at(idx, card);
                    } else {
                        close_window_at(idx);
                    }
                }
                KeyAction::Activate {
                    pid,
                    cgwid,
                    minimized,
                    on_other_desktop,
                } => {
                    // Commit ends the session: retire sticky and the published claim now (the visual
                    // order-out is deferred), so a re-summon cannot inherit them.
                    clear_sticky();
                    publish_panel_snapshot(false);
                    vanish_overlay();
                    // Same as on_cmd_released: no settings-window handling needed (see comment
                    // there); the raise is deferred by one runloop turn so the vanish commits first.
                    schedule_deferred_raise(pid, cgwid, minimized, on_other_desktop);
                    schedule_delayed_order_out();
                }
                KeyAction::Hide => hide_overlay(),
                KeyAction::None => {}
            }
        }
    });
}

pub(crate) extern "C" fn container_accepts_first_responder(_self: *mut c_void, _cmd: Sel) -> bool {
    callback_guard::bool("container_accepts_first_responder", false, || true)
}

/// Both layouts handle mouse-wheel and trackpad scrolling, preserving point-level deltas instead
/// of quantizing them to whole rows.
pub(crate) extern "C" fn container_scroll_wheel(_self: *mut c_void, _cmd: Sel, event: *mut c_void) {
    callback_guard::void("container_scroll_wheel", || unsafe {
        let delta_y: f64 = msg_send![event as *mut AnyObject, scrollingDeltaY];
        if delta_y.abs() < f64::EPSILON {
            return;
        }
        let precise: bool = msg_send![event as *mut AnyObject, hasPreciseScrollingDeltas];
        if precise {
            scroll_thumbnail_by_offset(-delta_y);
        } else {
            // Discrete mouse wheels still advance by a small point step instead of jumping to the
            // next row immediately.
            const DISCRETE_SCROLL_STEP: f64 = 40.0;
            scroll_thumbnail_by_offset(-delta_y.signum() * DISCRETE_SCROLL_STEP);
        }
    });
}

pub(crate) extern "C" fn container_mouse_entered(
    _self: *mut c_void,
    _cmd: Sel,
    event: *mut c_void,
) {
    callback_guard::void("container_mouse_entered", || unsafe {
        let point: NSPoint = msg_send![event as *mut AnyObject, locationInWindow];
        update_thumbnail_pointer_state(point);
    });
}

pub(crate) extern "C" fn container_mouse_exited(_self: *mut c_void, _cmd: Sel, event: *mut c_void) {
    callback_guard::void("container_mouse_exited", || unsafe {
        let point: NSPoint = msg_send![event as *mut AnyObject, locationInWindow];
        update_thumbnail_pointer_state(point);
    });
}

pub(crate) extern "C" fn thumbnail_scroller_mouse_entered(
    _self: *mut c_void,
    _cmd: Sel,
    event: *mut c_void,
) {
    callback_guard::void("thumbnail_scroller_mouse_entered", || unsafe {
        let point: NSPoint = msg_send![event as *mut AnyObject, locationInWindow];
        update_thumbnail_pointer_state(point);
    });
}

pub(crate) extern "C" fn thumbnail_scroller_mouse_moved(
    _self: *mut c_void,
    _cmd: Sel,
    event: *mut c_void,
) {
    callback_guard::void("thumbnail_scroller_mouse_moved", || unsafe {
        let point: NSPoint = msg_send![event as *mut AnyObject, locationInWindow];
        update_thumbnail_pointer_state(point);
    });
}

pub(crate) extern "C" fn thumbnail_scroller_mouse_exited(
    _self: *mut c_void,
    _cmd: Sel,
    event: *mut c_void,
) {
    callback_guard::void("thumbnail_scroller_mouse_exited", || unsafe {
        let point: NSPoint = msg_send![event as *mut AnyObject, locationInWindow];
        update_thumbnail_pointer_state(point);
    });
}

/// Visible thumb width from the HTML reference; the outer 14pt view remains the hit area.
const THUMB_SCROLLBAR_VISIBLE_W: f64 = 5.0;
/// Increase the HTML reference's edge inset to 6pt in the native panel so the capsule never looks flush with the viewport.
const THUMB_SCROLLBAR_EDGE: f64 = 22.0;
const THUMB_SCROLLBAR_MIN_KNOB_H: f64 = 24.0;

#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct ThumbnailScrollerGeometry {
    pub(crate) knob_y: f64,
    pub(crate) knob_h: f64,
    pub(crate) thumb_travel: f64,
}

/// Compute the capsule from the complete scroll range; drawing and dragging must share it.
pub(crate) fn thumbnail_scroller_geometry(
    track_h: f64,
    max_offset: f64,
    offset: f64,
) -> Option<ThumbnailScrollerGeometry> {
    if !track_h.is_finite() || !max_offset.is_finite() || max_offset <= f64::EPSILON {
        return None;
    }
    let track_len = track_h - THUMB_SCROLLBAR_EDGE * 2.0;
    if track_len <= 0.0 {
        return None;
    }
    let knob_h = crate::scroll_indicator_math::thumb_length(
        track_len,
        track_h,
        track_h + max_offset,
        THUMB_SCROLLBAR_MIN_KNOB_H,
    );
    let placement = crate::scroll_indicator_math::thumb_placement(
        THUMB_SCROLLBAR_EDGE,
        track_len,
        knob_h,
        offset,
        max_offset,
        // AppKit coordinates grow upward: offset 0 is the visual top of the content.
        crate::scroll_indicator_math::ThumbDirection::Reverse,
    )?;
    Some(ThumbnailScrollerGeometry {
        knob_y: placement.position,
        knob_h,
        thumb_travel: placement.travel,
    })
}

pub(super) unsafe fn update_thumbnail_pointer_state(window_point: NSPoint) {
    let Some(container) = (*CONTAINER.lock().unwrap()).map(|container| container.0) else {
        set_thumbnail_scroller_hover(false, false);
        return;
    };
    let container_point: NSPoint = msg_send![
        container,
        convertPoint: window_point,
        fromView: std::ptr::null::<AnyObject>()
    ];
    let container_bounds: NSRect = msg_send![container, bounds];
    let in_viewport = container_point.x >= container_bounds.origin.x
        && container_point.x <= container_bounds.origin.x + container_bounds.size.width
        && container_point.y >= container_bounds.origin.y
        && container_point.y <= container_bounds.origin.y + container_bounds.size.height;

    let Some(scroller) = thumbnail_scroller() else {
        set_thumbnail_scroller_hover(in_viewport, false);
        return;
    };
    let scroller_point: NSPoint = msg_send![
        scroller.0,
        convertPoint: window_point,
        fromView: std::ptr::null::<AnyObject>()
    ];
    let scroller_bounds: NSRect = msg_send![scroller.0, bounds];
    let in_scroller = scroller_point.x >= scroller_bounds.origin.x
        && scroller_point.x <= scroller_bounds.origin.x + scroller_bounds.size.width
        && scroller_point.y >= scroller_bounds.origin.y
        && scroller_point.y <= scroller_bounds.origin.y + scroller_bounds.size.height;
    let (max_offset, offset) = with_tab_state(|state_opt| match state_opt.as_ref() {
        Some(state) => (state.layout.scroll.max_offset, state.layout.scroll.offset),
        None => (0.0, 0.0),
    });
    let knob = thumbnail_scroller_geometry(scroller_bounds.size.height, max_offset, offset)
        .is_some_and(|geometry| {
            in_scroller && thumbnail_scroller_knob_contains(scroller_point.y, geometry)
        });
    set_thumbnail_scroller_hover(in_viewport || in_scroller, knob);
}

pub(super) fn thumbnail_scroll_offset_for_drag(
    start_offset: f64,
    start_y: f64,
    current_y: f64,
    max_offset: f64,
    thumb_travel: f64,
) -> f64 {
    crate::scroll_indicator_math::drag_offset(
        start_offset,
        start_y,
        current_y,
        max_offset,
        thumb_travel,
        crate::scroll_indicator_math::ThumbDirection::Reverse,
    )
}

/// Draw only the scrollbar capsule; the transparent indicator view owns hit testing and explicit dragging.
pub(crate) extern "C" fn thumbnail_scroller_draw_rect(
    scroller: *mut c_void,
    _cmd: Sel,
    _dirty_rect: NSRect,
) {
    callback_guard::void("thumbnail_scroller_draw_rect", || unsafe {
        let scroller = scroller as *mut AnyObject;
        let bounds: NSRect = msg_send![scroller, bounds];
        let (scroll, hover) = with_tab_state(|state_opt| match state_opt.as_ref() {
            Some(state) => (state.layout.scroll, state.layout.hover),
            None => Default::default(),
        });
        let Some(geometry) =
            thumbnail_scroller_geometry(bounds.size.height, scroll.max_offset, scroll.offset)
        else {
            return;
        };
        let inset_x = ((bounds.size.width - THUMB_SCROLLBAR_VISIBLE_W) / 2.0).max(0.0);
        let capsule = NSRect::new(
            NSPoint::new(inset_x, geometry.knob_y),
            NSSize::new(
                THUMB_SCROLLBAR_VISIBLE_W.min(bounds.size.width),
                geometry.knob_h,
            ),
        );
        let dark = match CONFIG.read().unwrap().appearance.theme.as_str() {
            "light" => false,
            "dark" => true,
            _ => system_dark_mode(),
        };
        let dragging = scroll.drag.is_some();
        let alpha =
            thumbnail_scroller_alpha(hover.scroller.viewport, hover.scroller.knob, dragging);
        let color: *mut AnyObject = if dark {
            msg_send![class!(NSColor), colorWithWhite: 1.0f64, alpha: alpha]
        } else {
            let color = 0x464E5C00 | u32::from((alpha * 255.0).round() as u8);
            hex_to_ns_color(color)
        };
        let _: () = msg_send![color, set];
        let path: *mut AnyObject = msg_send![
            class!(NSBezierPath),
            bezierPathWithRoundedRect: capsule,
            xRadius: THUMB_SCROLLBAR_VISIBLE_W / 2.0,
            yRadius: THUMB_SCROLLBAR_VISIBLE_W / 2.0
        ];
        let _: () = msg_send![path, fill];
    });
}

/// A nonactivating panel must deliver the first click to the scroller, otherwise the initial
/// drag press is discarded while Command is held.
pub(crate) extern "C" fn thumbnail_scroller_accepts_first_mouse(
    _self: *mut c_void,
    _cmd: Sel,
    _event: *mut c_void,
) -> bool {
    callback_guard::bool("thumbnail_scroller_accepts_first_mouse", true, || true)
}

/// Start dragging explicitly inside the nonactivating panel instead of relying on NSScroller tracking.
pub(crate) extern "C" fn thumbnail_scroller_mouse_down(
    _self: *mut c_void,
    _cmd: Sel,
    event: *mut c_void,
) {
    callback_guard::void("thumbnail_scroller_mouse_down", || unsafe {
        let scroller = _self as *mut AnyObject;
        let location: NSPoint = msg_send![event as *mut AnyObject, locationInWindow];
        update_thumbnail_pointer_state(location);
        let point: NSPoint = msg_send![
            scroller,
            convertPoint: location,
            fromView: std::ptr::null::<AnyObject>()
        ];
        let bounds: NSRect = msg_send![scroller, bounds];
        let (max_offset, current_offset) = with_tab_state(|state_opt| match state_opt.as_ref() {
            Some(state) => (state.layout.scroll.max_offset, state.layout.scroll.offset),
            None => (0.0, 0.0),
        });
        let Some(geometry) =
            thumbnail_scroller_geometry(bounds.size.height, max_offset, current_offset)
        else {
            return;
        };
        let inside_knob = thumbnail_scroller_knob_contains(point.y, geometry);
        let start_offset = if inside_knob || geometry.thumb_travel <= 0.0 {
            current_offset
        } else {
            let target_progress =
                ((geometry.knob_y + geometry.thumb_travel + geometry.knob_h / 2.0 - point.y)
                    / geometry.thumb_travel)
                    .clamp(0.0, 1.0);
            target_progress * max_offset
        };
        if !inside_knob {
            set_thumbnail_scroll_offset(start_offset, max_offset);
        }
        with_tab_state(|state_opt| {
            if let Some(state) = state_opt.as_mut() {
                state.layout.scroll.drag = Some(ThumbnailScrollDrag {
                    start_y: point.y,
                    start_offset,
                    max_offset,
                    thumb_travel: geometry.thumb_travel,
                });
            }
        });
        invalidate_thumbnail_scroller();
    });
}

pub(crate) extern "C" fn thumbnail_scroller_mouse_dragged(
    _self: *mut c_void,
    _cmd: Sel,
    event: *mut c_void,
) {
    callback_guard::void("thumbnail_scroller_mouse_dragged", || unsafe {
        let Some(drag) = with_tab_state(|state_opt| {
            state_opt
                .as_ref()
                .and_then(|state| state.layout.scroll.drag)
        }) else {
            return;
        };
        let scroller = _self as *mut AnyObject;
        let location: NSPoint = msg_send![event as *mut AnyObject, locationInWindow];
        let point: NSPoint = msg_send![
            scroller,
            convertPoint: location,
            fromView: std::ptr::null::<AnyObject>()
        ];
        let next = thumbnail_scroll_offset_for_drag(
            drag.start_offset,
            drag.start_y,
            point.y,
            drag.max_offset,
            drag.thumb_travel,
        );
        set_thumbnail_scroll_offset(next, drag.max_offset);
    });
}

pub(crate) extern "C" fn thumbnail_scroller_mouse_up(
    _self: *mut c_void,
    _cmd: Sel,
    event: *mut c_void,
) {
    callback_guard::void("thumbnail_scroller_mouse_up", || {
        clear_thumbnail_scroll_drag();
        unsafe {
            let point: NSPoint = msg_send![event as *mut AnyObject, locationInWindow];
            update_thumbnail_pointer_state(point);
        }
        invalidate_thumbnail_scroller();
    });
}

/// Update the scroller track, knob proportion, and position; hide it when there is no overflow.
///
/// `input` is the caller's transaction snapshot: the track's height depends on the footer band, so
/// this must be the same theme the panel was laid out with, not a second reading of the config.
pub(super) unsafe fn update_thumbnail_scroller(
    input: &crate::theme::ThemeInput,
    panel_w: f64,
    panel_h: f64,
    overflowed: bool,
    row_count: usize,
    max_rows: usize,
) {
    let Some(scroller) = thumbnail_scroller() else {
        return;
    };
    if !overflowed || row_count <= max_rows || max_rows == 0 {
        let _: () = msg_send![scroller.0, setHidden: true];
        return;
    }
    let footer_h = footer_band_h(input);
    // With the title off the gear floats in this same trailing column and is added to the view
    // hierarchy first, so the track has to start above it or the two hit areas overlap.
    let bottom = footer_h + crate::theme::footer_control_bottom_reserve(input);
    let frame = NSRect::new(
        NSPoint::new(
            panel_w - H_PADDING - THUMB_SCROLLBAR_W + THUMB_SCROLLBAR_W / 2.0,
            bottom,
        ),
        NSSize::new(THUMB_SCROLLBAR_W, (panel_h - bottom).max(1.0)),
    );
    // Keep the hit view's frame stable during dragging; card rebuilds only refresh the capsule.
    let dragging = with_tab_state(|state_opt| {
        state_opt
            .as_ref()
            .is_some_and(|state| state.layout.scroll.drag.is_some())
    });
    if !dragging {
        let _: () = msg_send![scroller.0, setFrame: frame];
    }
    let _: () = msg_send![scroller.0, setHidden: false];
    let _: () = msg_send![scroller.0, setNeedsDisplay: true];
}

/// Override for the borderless overlay window: allow it to become key (otherwise it
/// receives no keyboard events).
pub(crate) extern "C" fn overlay_window_can_become_key(_self: *mut c_void, _cmd: Sel) -> bool {
    callback_guard::bool("overlay_window_can_become_key", true, || true)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn card_center_x_is_x_plus_half_the_width() {
        let rects = [(0usize, 100.0, 40.0, 60.0), (1usize, 300.0, 40.0, 80.0)];
        assert_eq!(card_center_x(&rects, 0), Some(130.0));
        assert_eq!(card_center_x(&rects, 1), Some(340.0));
        assert_eq!(card_center_x(&rects, 7), None);
    }
}
