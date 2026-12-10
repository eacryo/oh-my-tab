//! Switcher overlay & card UI: statics for the overlay/container/status bar, the card<->index
//! map, keyboard/mouse callbacks, and the overlay's show/hide/refresh/card-build/theme-apply
//! rendering. activate_and_raise raises the target window. KEY_* are keyboard-navigation key
//! codes.

use objc2::runtime::{AnyObject, Sel};
use objc2::{class, msg_send, sel};
use objc2_foundation::{NSPoint, NSRect, NSSize};
use std::collections::{HashMap, HashSet};
use std::ffi::c_void;
use std::ffi::CString;
use std::ops::Range;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{LazyLock, Mutex, OnceLock};
use std::time::Instant; // TIMING-DEBUG

use crate::callback_guard;
use crate::config::CONFIG;
use crate::event_tap;
use crate::event_tap::keyboard;
use crate::ffi::*;
use crate::i18n::t;
use crate::icon_cache::extract_icon_to_cache;
use crate::theme::*;
use crate::window_collector::{
    bump_window_mru, raise_window_ax_async, raise_window_fast, sort_windows_by_mru, MruMap,
    WindowInfo,
};
use crate::window_server;
// cross-module shared state (owned by main.rs)
use crate::window_refresh::request_window_refresh;
use crate::with_tab_state;
use crate::AppState;
use crate::LayoutProjectionGuard;
use crate::{log_debug, log_info, WINDOW_COUNT};

pub(crate) const KEY_TAB: u16 = keyboard::VK_TAB;
pub(crate) const KEY_LEFT: u16 = keyboard::VK_LEFT;
pub(crate) const KEY_RIGHT: u16 = keyboard::VK_RIGHT;
pub(crate) const KEY_DOWN: u16 = keyboard::VK_DOWN;
pub(crate) const KEY_UP: u16 = keyboard::VK_UP;
pub(crate) const KEY_ESCAPE: u16 = 53;
pub(crate) const KEY_RETURN: u16 = 36;
pub(crate) const KEY_DELETE: u16 = 51; // Backspace
/// NSEventModifierFlagShift; it shares the Shift bit with CGEvent flags.
const NSEVENT_MODIFIER_FLAG_SHIFT: u64 = 0x0002_0000;
const NSEVENT_MODIFIER_FLAG_OPTION: u64 = 0x0008_0000;
const NSEVENT_MODIFIER_FLAG_COMMAND: u64 = 0x0010_0000;
/// The close-button tag on a card (used to find it for hover show/hide; the card
/// index is NOT stored in the tag).
pub(crate) const CLOSE_BTN_TAG: isize = 0xE7F1;
/// Tag used to find the icon view for the selected-state nudge without relying on
/// property accessors on the dynamically registered ObjC card class.
pub(crate) const ICON_VIEW_TAG: isize = 0xE7F2;
/// Tag for the thumbnail-mode preview container (used for its selected border and
/// to identify cards that receive the whole-card lift).
const THUMB_PREVIEW_TAG: isize = 0xE7F3;
/// Tag for the selected-state 2pt outer ring, built by both card layouts (thumbnail and icon-only).
const THUMB_SELECTION_RING_TAG: isize = 0xE7F4;
/// Tags for the two preview-corner status badges. They exist so a view-tree runner can assert that
/// a card actually drew a badge (the decoded flags alone are satisfied by a card that never reached
/// the renderer, and pixels are not a gate).
pub(crate) const THUMB_FULLSCREEN_BADGE_TAG: isize = 0xE7F5;
pub(crate) const THUMB_VISIBILITY_BADGE_TAG: isize = 0xE7F6;
/// Tag for the scrim behind the icon-only card's close button. The button sits over the icon
/// rather than over a filled plate, so the glyph needs its own chip to stay readable.
pub(crate) const CLOSE_SCRIM_TAG: isize = 0xE7F7;
/// Compile-time invariant: the thumbnail layout's ring reaches `theme::OVERLAY_RING_INSET` outside its
/// card, and the room the card area keeps below its last row has to cover that or the footer's edge
/// clips the ring. The icon-only plate sits at the card's own edge
/// (`theme::SELECTION_CARD_INSET == 0`) and draws nothing outside it.
const _: () = assert!(
    crate::theme::THUMB_BOTTOM_INSET >= crate::theme::OVERLAY_RING_INSET,
    "the card area's bottom inset must cover the thumbnail ring's outward reach"
);
/// The card area's inset above its first row, held here as a local stand-in for
/// `theme::THUMB_TOP_INSET` (private to that module). The no-footer room below the last row is
/// defined to match it, so the two must stay equal; `show_overlay` debug-asserts the value against
/// the layout's own `content_inset`.
const CARD_AREA_TOP_INSET: f64 = 32.0;

/// Extra room the card area takes below its last row while the footer band is absent.
///
/// The band is what holds the card area off the panel's bottom edge while the window-title text is
/// shown. Collapsed to zero it leaves only `theme::THUMB_BOTTOM_INSET` (8pt, the selection ring's
/// outward reach) against `CARD_AREA_TOP_INSET` above the first row, so the panel's whitespace is
/// visibly lopsided. The panel height, the document height and every card's document y grow by this
/// room together, which keeps the card viewport, the scrollbar, the floating settings gear and every
/// frame-based hit test in one coordinate system instead of only moving what is drawn.
fn no_footer_bottom_slack(input: &crate::theme::ThemeInput) -> f64 {
    if crate::theme::footer_band_h_test_pinned(input) > 0.0 {
        return 0.0;
    }
    (CARD_AREA_TOP_INSET - crate::theme::THUMB_BOTTOM_INSET).max(0.0)
}

/// Distance that the icon and, in icon-only mode, the selection plate nested around it move
/// upward when selected, so the icon stays centred inside the plate.
const SELECTED_CONTENT_NUDGE: f64 = 2.0;
/// The mockup's `.item.selected { transform: translateY(-1px) }`: AppKit's y axis is
/// positive upward, so the thumbnail card root uses +1pt and lifts its caption, preview,
/// and surface as one unit.
const SELECTED_CARD_LIFT: f64 = 1.0;
/// Duration of the slot-collapse/reflow animation; the whole transition stays in one AppKit transaction.
const CARD_CLOSE_ANIMATION_DURATION: f64 = crate::theme::ANIMATION_DURATION_MEDIUM;

pub(crate) static OVERLAY_WINDOW: MainThreadSlot<Option<ObjPtr>> =
    unsafe { MainThreadSlot::new(None) };
pub(crate) static CONTAINER: MainThreadSlot<Option<ObjPtr>> = unsafe { MainThreadSlot::new(None) };
/// Persistent card document view; scrolling moves CONTAINER bounds instead of rebuilding cards.
pub(crate) static CARD_DOCUMENT: MainThreadSlot<Option<ObjPtr>> =
    unsafe { MainThreadSlot::new(None) };
pub(crate) static STATUS_LABEL: MainThreadSlot<Option<ObjPtr>> =
    unsafe { MainThreadSlot::new(None) };
/// Native vertical scroller shown when the thumbnail rows overflow the viewport.
pub(crate) static THUMB_SCROLLER: MainThreadSlot<Option<ObjPtr>> =
    unsafe { MainThreadSlot::new(None) };
/// The switcher panel's installed backdrop (glass / frost / opaque), kept for hot-reload
/// property updates and material swaps.
pub(crate) static OVERLAY_BACKDROP: MainThreadSlot<Option<crate::glass::InstalledBackdrop>> =
    unsafe { MainThreadSlot::new(None) };
pub(crate) static CARD_CLASS: Mutex<Option<StaticClass>> = Mutex::new(None);

/// Copy a main-thread UI pointer out of its slot before calling AppKit.
///
/// Copy the main-thread UI pointer out of its slot before calling AppKit. Some AppKit methods
/// synchronously deliver Objective-C notifications; keeping the `RefMut` alive across such a
/// call lets a re-entered callback hit the same slot and panic with `BorrowMutError`.
pub(super) fn overlay_window_ptr() -> Option<*mut AnyObject> {
    OVERLAY_WINDOW
        .lock()
        .unwrap()
        .as_ref()
        .map(|window| window.0)
}

pub(super) fn overlay_container_ptr() -> Option<*mut AnyObject> {
    CONTAINER
        .lock()
        .unwrap()
        .as_ref()
        .map(|container| container.0)
}

/// Register the OhMyTabCardView class; ownership lives in this module.
pub(crate) fn register_card_class() {
    unsafe {
        let name = CString::new("OhMyTabCardView").unwrap();
        let superclass = class!(NSView) as *const _ as *mut AnyObject;
        let cls = objc_allocateClassPair(superclass, name.as_ptr(), 0);
        let types_v_obj = CString::new("v@:@").unwrap();
        class_addMethod(
            cls,
            sel!(mouseDown:),
            card_mouse_down as *mut c_void,
            types_v_obj.as_ptr(),
        );
        class_addMethod(
            cls,
            sel!(mouseEntered:),
            card_mouse_entered as *mut c_void,
            types_v_obj.as_ptr(),
        );
        objc_registerClassPair(cls);
        *CARD_CLASS.lock().unwrap() = Some(StaticClass(cls as *const objc2::runtime::AnyClass));
    }
}
/// Maps card view pointer (as usize) -> card index, avoiding property accessor
/// msg_send! issues on dynamically-registered ObjC classes.
pub(crate) static CARD_INDEX_MAP: LazyLock<Mutex<HashMap<usize, usize>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));
/// Maps a card view pointer to its stable window identity.  Unlike the index map, this remains
/// valid when MRU sorting changes the order of `TAB_STATE.windows` between summons.
static CARD_KEY_MAP: LazyLock<Mutex<HashMap<usize, WindowKey>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));
/// Content/layout signature for each rendered card.  A matching signature allows the view tree
/// to be reused; changes such as a new title, icon, minimized state, or card dimensions replace
/// only that card.
static CARD_SIGNATURES: LazyLock<Mutex<HashMap<usize, CardSignature>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));
/// The plan each card view was built from, keyed by view pointer like the other card maps.
///
/// The selection refresh reads its geometry from here instead of measuring the live subviews:
/// measuring them would be a second derivation of the same numbers, and the two would drift.
static CARD_PLANS: LazyLock<Mutex<HashMap<usize, CardPlan>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));
/// Last resolved palette used by `apply_theme`; prevents unrelated config changes from forcing
/// a full thumbnail recapture when the effective light/dark appearance is unchanged.
static LAST_APPLIED_THEME_DARK: Mutex<Option<bool>> = Mutex::new(None);

/// Window currently playing its exit animation; uses stable identity instead of a transient index.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct PendingCardClose {
    pid: i32,
    cgwid: u32,
    animation_finished: bool,
    ax_result: Option<bool>,
    original_panel_frame: NSRect,
    original_container_frame: NSRect,
    original_document_frame: NSRect,
    original_bounds_origin: NSPoint,
    original_frames: HashMap<WindowKey, NSRect>,
    final_frames: HashMap<WindowKey, NSRect>,
    final_row_ranges: Vec<Range<usize>>,
    final_panel_frame: NSRect,
    final_container_frame: NSRect,
    final_document_frame: NSRect,
    final_bounds_origin: NSPoint,
    final_overflowed: bool,
    original_document_h: f64,
    final_document_h: f64,
    final_scroll_max_offset: f64,
    final_scroll_offset: f64,
}

type WindowKey = (i32, u32);
/// Single-slot value result from the background AX close; the worker never mutates the
/// main-thread animation state directly.
static CARD_CLOSE_AX_RESULT: Mutex<Option<(WindowKey, bool)>> = Mutex::new(None);

#[derive(Clone, Debug, PartialEq, Eq)]
struct CardSignature {
    app_name: String,
    window_title: String,
    icon_path: Option<String>,
    minimized: bool,
    app_hidden: bool,
    fullscreen: bool,
    /// Whether the card presents a window of another desktop (icon-only). A window that moves
    /// between desktops must Replace, or reuse would keep a captured thumbnail attached to a
    /// window that can no longer be captured.
    on_other_desktop: bool,
    /// Resolved light/dark state used when the card's text and layers were painted.
    theme_dark: bool,
    card_width_bits: u64,
    card_height_bits: u64,
    card_radius_bits: u64,
    title_font_bits: u64,
    app_name_font_bits: u64,
    thumbnail_layout: bool,
    /// Whether the caption includes the app name; a toggle must force Replace, or reuse
    /// would keep the old caption.
    show_app_name_in_cards: bool,
    thumbnail_capture_allowed: bool,
    /// Cached-thumbnail version the card was painted with; a bump means the frame
    /// changed since and the card must be rebuilt instead of reused.
    thumb_epoch: u64,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum CardReconcileAction {
    Create,
    Reuse,
    Replace,
}

fn card_reconcile_action(
    existing: Option<&CardSignature>,
    desired: &CardSignature,
) -> CardReconcileAction {
    match existing {
        None => CardReconcileAction::Create,
        Some(current) if current == desired => CardReconcileAction::Reuse,
        Some(_) => CardReconcileAction::Replace,
    }
}

fn card_signature(
    window: &WindowInfo,
    frame: NSRect,
    input: &crate::theme::ThemeInput,
    thumbnail_layout: bool,
    thumbnail_capture_allowed: bool,
) -> CardSignature {
    CardSignature {
        app_name: window.app_name.clone(),
        window_title: window.window_title.clone(),
        icon_path: window.icon_path.clone(),
        minimized: window.minimized,
        app_hidden: window.app_hidden,
        fullscreen: window.fullscreen,
        on_other_desktop: window.on_other_desktop,
        theme_dark: input.dark,
        card_width_bits: frame.size.width.to_bits(),
        card_height_bits: frame.size.height.to_bits(),
        card_radius_bits: crate::theme::overlay_card_radius(input).to_bits(),
        title_font_bits: crate::theme::card_title_font_size(input).to_bits(),
        app_name_font_bits: crate::theme::card_app_name_font_size(input).to_bits(),
        thumbnail_layout,
        show_app_name_in_cards: crate::theme::show_app_name_in_cards(input),
        thumbnail_capture_allowed,
        // The frame version joins the signature: any frame replacement (seed ->
        // real, activation refresh, appearance recapture) mismatches the next
        // summon's signature and forces a Replace, so reuse can never freeze a
        // stale image (constant 0 in icon mode, no churn).
        thumb_epoch: crate::thumbnail::frame_epoch(window.pid, window.window_id),
    }
}

type CardPlacementFrame = (usize, f64, f64, f64);

/// Explicit drag state for the custom scrollbar.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct ThumbnailScrollDrag {
    start_y: f64,
    start_offset: f64,
    max_offset: f64,
    thumb_travel: f64,
}

/// Scrollbar hover state: increase thumb visibility over the viewport, then one more level over the
/// thumb.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct ThumbnailScrollerHover {
    viewport: bool,
    knob: bool,
}

/// The current flow layout's results.
///
/// Every field is derived on the summon path (`show_overlay`) and then read by the code that has to
/// agree with that decision later: the scroller, the wheel and drag offset clamping, the navigation
/// that keeps the selection visible, and the post-close reflow.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct FlowLayoutState {
    /// Global window-index range currently rendered; the authoritative window list is never
    /// truncated.
    pub(crate) visible_range: Option<Range<usize>>,
    /// Stable row ranges for the complete flow layout, used for row scrolling and keeping the
    /// selection visible.
    pub(crate) row_ranges: Option<Vec<Range<usize>>>,
    /// Maximum number of rows visible in the current panel.
    pub(crate) max_rows: usize,
    /// Content inset; the post-close reflow must reuse it or the cards jump.
    pub(crate) content_inset: f64,
    /// The current layout's height budget; the post-close reflow reuses it so both paths follow the
    /// same "decided by the cards, capped by the budget" rule. Infinite means "no layout yet", so
    /// the reflow cannot clamp the panel down to zero.
    pub(crate) panel_max_h: f64,
    /// Whether the teaser fits the budget without costing a whole row in the current layout; the
    /// post-close reflow reuses the same verdict.
    pub(crate) teaser_fits: bool,
    /// Current full-layout row pitch (card height + row gap), reused by whole-row keyboard
    /// navigation.
    pub(crate) row_pitch: f64,
    /// Current preview pixel demand, reused when scrolling into a new row.
    pub(crate) capture_target_px_h: u32,
}

impl Default for FlowLayoutState {
    fn default() -> Self {
        FlowLayoutState {
            visible_range: None,
            row_ranges: None,
            max_rows: 1,
            content_inset: 0.0,
            panel_max_h: f64::INFINITY,
            teaser_fits: false,
            row_pitch: 1.0,
            capture_target_px_h: 512,
        }
    }
}

/// The viewport's scroll position.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub(crate) struct ScrollState {
    /// First row of the scrolling viewport; zero starts at the top of the MRU list.
    pub(crate) row: usize,
    /// Point offset from the top of the scrolling content, allowing cards to cross viewport edges
    /// smoothly.
    pub(crate) offset: f64,
    /// Maximum point offset allowed by the current complete layout.
    pub(crate) max_offset: f64,
    /// Current thumbnail document height excluding the status bar, used for the clip-view range.
    pub(crate) document_height: f64,
    /// The custom scrollbar's explicit drag, while one is in progress.
    pub(crate) drag: Option<ThumbnailScrollDrag>,
}

/// Pointer-driven view state: scrollbar hover, the vertical-navigation anchor and the
/// "the pointer has moved" gate.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub(crate) struct HoverState {
    pub(crate) scroller: ThumbnailScrollerHover,
    /// Preferred horizontal center retained across consecutive vertical moves; reset by horizontal
    /// navigation, mouse selection, and a fresh summon.
    pub(crate) nav_anchor_x: Option<f64>,
    /// Prevents hover-selection on the card under the cursor when the window first opens. Reset on
    /// a fresh summon and flipped to true on the first mouse move.
    pub(crate) mouse_moved: bool,
}

/// The overlay's layout and rendered-view state, carried on `AppState` so that a decision, once
/// made, is read back as a value rather than recomputed at each reader.
#[derive(Clone, Debug, Default)]
pub(crate) struct SwitcherLayout {
    pub(crate) flow: FlowLayoutState,
    pub(crate) scroll: ScrollState,
    pub(crate) hover: HoverState,
    /// The exit animation in progress, if any. Only the animation state lives here; the AX
    /// worker's result travels through `CARD_CLOSE_AX_RESULT`, across the thread boundary.
    pub(crate) close: Option<PendingCardClose>,
}

impl SwitcherLayout {
    /// The state an overlay that has never laid anything out starts from.
    pub(crate) fn new() -> Self {
        Self::default()
    }

    /// One value to hand out: the projection guard already refuses a worker thread, so a copy is
    /// the right shape for a reader and keeps it out of the borrow.
    pub(crate) fn snapshot(&self) -> SwitcherLayout {
        self.clone()
    }
}

/// Whether the overlay currently activates windows on hover.
pub(crate) fn activates_on_hover() -> bool {
    crate::config::CONFIG
        .read()
        .map(|config| config.windows.activation_mode != "click")
        .unwrap_or(true)
}

pub(crate) fn thumbnail_scroller() -> Option<ObjPtr> {
    *THUMB_SCROLLER.lock().unwrap()
}

mod callbacks;
mod cancel;
mod card_close;
mod cards;
mod footer_settings;
pub(crate) mod hover;
// Visible to the crate so the pool helper's own test can exercise it (see panel_keys.rs).
pub(crate) mod panel_keys;
pub(crate) use callbacks::show_overlay_for_development;
use callbacks::*;
use cancel::*;
use cards::*;
pub(crate) use cards::{smoke_card_badges, smoke_selection_ring};
pub(crate) use footer_settings::{
    footer_settings_frame, make_footer_settings_button,
    refresh_localized_strings as refresh_footer_settings_strings, FOOTER_SETTINGS_BUTTON,
};
pub(crate) use panel_keys::smoke_panel_key_equivalent;
pub(crate) use panel_keys::{
    clear_sticky, is_sticky, on_panel_action_refresh, overlay_window_perform_key_equivalent,
    publish_panel_snapshot, take_action_focus,
};

use card_close::*;
pub(crate) use card_close::{
    begin_close_window_at, card_close_in_progress, card_mouse_down, card_mouse_entered,
    make_close_button, on_card_close_ax_result, on_card_close_finished, on_close_card,
    on_cmd_release_diagnostic, on_cmd_released, reset_close_button_hover,
};
use hover::*;
pub(crate) use hover::{container_mouse_moved, on_deferred_scroll_hover};
// Entry points exposed to the rest of the crate (implemented in the child modules).
pub(crate) use callbacks::{
    commit_first_summon, container_accepts_first_responder, container_key_down,
    container_mouse_entered, container_mouse_exited, container_scroll_wheel,
    navigate_visible_switcher_vertical, on_cmd_shift_tab_pressed, on_cmd_tab_pressed,
    on_first_summon_timeout, overlay_window_can_become_key, show_first_summon,
    step_visible_switcher, thumbnail_scroller_accepts_first_mouse, thumbnail_scroller_draw_rect,
    thumbnail_scroller_geometry, thumbnail_scroller_mouse_down, thumbnail_scroller_mouse_dragged,
    thumbnail_scroller_mouse_entered, thumbnail_scroller_mouse_exited,
    thumbnail_scroller_mouse_moved, thumbnail_scroller_mouse_up,
};
pub(crate) use cancel::{
    apply_backdrop_material, apply_theme, close_window_at, extract_uncached_icons,
    install_click_to_cancel, install_overlay_edge, on_deferred_raise, on_delayed_order_out,
    rebuild_cards, refresh_highlight, refresh_thumbnail_previews, switcher_backdrop_options,
    vanish_overlay,
};
pub(crate) use cards::{create_card_view, show_overlay};
pub(crate) use cards::{CardLayout, CardPlan};
// Only the thumbnail unit tests use crate::overlay::nsimage_from_cgimage (cards.rs
// also calls it internally).
#[cfg(test)]
pub(crate) use cards::nsimage_from_cgimage;

/// Read the card index from the card index map (keyed by view pointer).
/// This avoids msg_send! encoding issues with property accessors on
/// dynamically-registered ObjC classes.
pub(crate) fn get_card_index(view: *mut AnyObject) -> Option<usize> {
    let map = CARD_INDEX_MAP.lock().unwrap();
    map.get(&(view as usize)).copied()
}

fn card_document() -> Option<*mut AnyObject> {
    CARD_DOCUMENT.lock().unwrap().map(|document| document.0)
}

unsafe fn card_views(document: *mut AnyObject) -> Vec<*mut AnyObject> {
    let subviews: *mut AnyObject = msg_send![document, subviews];
    let count: usize = msg_send![subviews, count];
    (0..count)
        .map(|i| msg_send![subviews, objectAtIndex: i])
        .filter(|view| get_card_index(*view).is_some())
        .collect()
}

/// A2: the switcher panel's rect in screen points, top-left origin -- the convention the clipboard
/// picker's A2 state uses, so a scenario addresses the panel the same way on every surface.
pub(crate) fn panel_rect_for_e2e() -> Option<(f64, f64, f64, f64)> {
    let window = overlay_window_ptr()?;
    unsafe {
        let frame = crate::glass::panel_frame_of(window);
        let screen_frame = hover::primary_screen_frame()?;
        Some((
            frame.origin.x,
            screen_frame.size.height - (frame.origin.y + frame.size.height),
            frame.size.width,
            frame.size.height,
        ))
    }
}

/// Whether the switcher panel is really on screen (AppKit's answer, not our own intent flag).
pub(crate) fn panel_is_visible_for_e2e() -> bool {
    overlay_window_ptr().is_some_and(|window| unsafe {
        let visible: bool = msg_send![window, isVisible];
        visible
    })
}

/// A2: the footer gear's rect in SCREEN points, top-left origin, plus whether it clears the status
/// text. AX cannot express a subview's frame, so the app states the fact instead of a scenario
/// guessing -- and in the same coordinate space the picker's own gear is reported in.
pub(crate) fn footer_settings_rect_for_e2e() -> Option<(f64, f64, f64, f64, bool)> {
    let button = *FOOTER_SETTINGS_BUTTON.lock().unwrap();
    let label = *STATUS_LABEL.lock().unwrap();
    let button = button?;
    let label = label?;
    let panel = panel_rect_for_e2e()?;
    unsafe {
        let button_frame: NSRect = msg_send![button.0, frame];
        let label_frame: NSRect = msg_send![label.0, frame];
        // A hidden title has no text to be cleared, so the fact reported is "nothing overlaps it".
        // Its frame is deliberately left stale-looking rather than zeroed: the A1 smoke asserts the
        // gear's geometry against the band, not against this label's frame.
        let label_hidden: bool = msg_send![label.0, isHidden];
        Some((
            panel.0 + button_frame.origin.x,
            // The panel rect's y is already top-left; the button's y is measured up from the
            // panel's bottom edge, so flip it within the panel before adding.
            panel.1 + (panel.3 - (button_frame.origin.y + button_frame.size.height)),
            button_frame.size.width,
            button_frame.size.height,
            label_hidden || !rects_overlap(button_frame, label_frame),
        ))
    }
}

/// A1: whether two rectangles overlap (touching edges do not count).
pub(crate) fn rects_overlap(a: NSRect, b: NSRect) -> bool {
    a.origin.x < b.origin.x + b.size.width
        && b.origin.x < a.origin.x + a.size.width
        && a.origin.y < b.origin.y + b.size.height
        && b.origin.y < a.origin.y + a.size.height
}

/// A1 smoke: a real mouse-down on the footer gear ARMS the press.
///
/// Why this probe and not performClick:: performClick: sends the action directly and never calls
/// mouseDown:, so it cannot see a widget whose mouseDown: override is broken. This feeds the same
/// NSEvent type the window server delivers and checks the override ran (the press was armed).
///
/// Evidence boundary: AppKit clears the cell's highlighted state when the tracking loop ends, so
/// isHighlighted cannot witness "super ran" here. That the press then dispatches an action is
/// verified by the A2 click scenario against the running app -- this probe does not claim it.
pub(crate) unsafe fn smoke_footer_settings_mouse_down_arms() -> Result<(), String> {
    let button = FOOTER_SETTINGS_BUTTON
        .lock()
        .unwrap()
        .as_ref()
        .map(|b| b.0)
        .ok_or_else(|| "the footer settings button was never created".to_string())?;
    footer_settings::disarm();
    let event: *mut AnyObject = msg_send![
        class!(NSEvent),
        mouseEventWithType: 1isize, // NSEventTypeLeftMouseDown
        location: NSPoint::new(1.0, 1.0),
        modifierFlags: 0u64,
        timestamp: 0.0f64,
        windowNumber: 0isize,
        context: std::ptr::null_mut::<AnyObject>(),
        eventNumber: 0isize,
        clickCount: 1isize,
        pressure: 1.0f32
    ];
    if event.is_null() {
        return Err("could not build a synthetic mouse-down event".to_string());
    }
    let _: () = msg_send![button, mouseDown: event];
    if !footer_settings::is_armed() {
        return Err("the gear's mouseDown: never ran (the press was not armed)".to_string());
    }
    // AppKit clears the highlighted state when its tracking loop ends, so isHighlighted is
    // NOT a reliable "super ran" witness here. This probe honestly reports only that the
    // override ran and armed the press; that the press then dispatches an action is what the
    // A2 click scenario against the running app covers, not claimed here.
    // Leave no press behind.
    let up: *mut AnyObject = msg_send![
        class!(NSEvent),
        mouseEventWithType: 2isize, // NSEventTypeLeftMouseUp
        location: NSPoint::new(1.0, 1.0),
        modifierFlags: 0u64,
        timestamp: 0.0f64,
        windowNumber: 0isize,
        context: std::ptr::null_mut::<AnyObject>(),
        eventNumber: 0isize,
        clickCount: 1isize,
        pressure: 0.0f32
    ];
    if !up.is_null() {
        let _: () = msg_send![button, mouseUp: up];
    }
    footer_settings::disarm();
    Ok(())
}

/// A1 smoke: the footer gear's click wiring is real -- action, target, and a target that actually
/// answers the selector.
///
/// This is the cheap half of the check. It catches an unregistered selector and a missing target,
/// but it deliberately does NOT claim to prove the button dispatches on a real press: performClick:
/// sends the action directly and never runs mouseDown:, so a probe built on it passes even for a
/// button whose mouseDown: override forgot to call super. That defect is covered by
/// smoke_footer_settings_button_fits (geometry) plus the A2 click scenario, and this comment says so
/// rather than implying a guarantee this cannot give.
pub(crate) unsafe fn smoke_footer_settings_click_wiring() -> Result<(), String> {
    let button = FOOTER_SETTINGS_BUTTON
        .lock()
        .unwrap()
        .as_ref()
        .map(|b| b.0)
        .ok_or_else(|| "the footer settings button was never created".to_string())?;
    let action: Sel = msg_send![button, action];
    if action != sel!(openSwitcherSettings:) {
        return Err("the footer gear's action is not openSwitcherSettings:".to_string());
    }
    let target: *mut AnyObject = msg_send![button, target];
    if target.is_null() {
        return Err("the footer gear has no target".to_string());
    }
    let responds: bool = msg_send![
        target,
        respondsToSelector: sel!(openSwitcherSettings:)
    ];
    if !responds {
        // Without this the first real click raises doesNotRecognizeSelector and aborts the process.
        return Err(
            "the footer gear's target does not implement openSwitcherSettings:".to_string(),
        );
    }
    Ok(())
}

/// A1 smoke: the footer gear lies inside the footer band and never overlaps the status text.
///
/// Reads the REAL view tree (the button's and the label's own frames), because the defect this
/// guards is a layout one: a title long enough to reach the gear, or a gear whose corner inset
/// pushed it out of the band.
pub(crate) unsafe fn smoke_footer_settings_button_fits() -> Result<(), String> {
    let button = FOOTER_SETTINGS_BUTTON
        .lock()
        .unwrap()
        .as_ref()
        .map(|b| b.0)
        .ok_or_else(|| "the footer settings button was never created".to_string())?;
    let label = STATUS_LABEL
        .lock()
        .unwrap()
        .as_ref()
        .map(|l| l.0)
        .ok_or_else(|| "the status label was never created".to_string())?;
    let window =
        overlay_window_ptr().ok_or_else(|| "the overlay window was never created".to_string())?;
    let band = footer_band_h(&crate::theme::ThemeInput::current());
    let button_frame: NSRect = msg_send![button, frame];
    let label_frame: NSRect = msg_send![label, frame];
    if button_frame.size.width < crate::theme::FOOTER_CONTROL_SIZE - 0.5
        || button_frame.size.height < crate::theme::FOOTER_CONTROL_SIZE - 0.5
    {
        return Err(format!(
            "the gear is {}x{}, smaller than the {}pt control",
            button_frame.size.width,
            button_frame.size.height,
            crate::theme::FOOTER_CONTROL_SIZE
        ));
    }
    let window_frame: NSRect = msg_send![window, frame];
    if band > 0.0 {
        // Title shown: the band holds the control, vertically centred.
        if button_frame.origin.y < -0.5
            || button_frame.origin.y + button_frame.size.height > band + 0.5
        {
            return Err(format!(
                "the gear at y={:.1}..{:.1} is outside the {:.1}pt footer band",
                button_frame.origin.y,
                button_frame.origin.y + button_frame.size.height,
                band
            ));
        }
    } else {
        // Title hidden: there is no band, so the control floats in the panel's bottom-right corner.
        // It must still be fully inside the panel and its bottom margin must stay the documented
        // corner margin -- a control dragged into the panel's rounded corner would be clipped.
        let margin = crate::theme::FOOTER_FLOAT_MARGIN;
        if button_frame.origin.y < margin - 0.5
            || button_frame.origin.y + button_frame.size.height
                > margin + crate::theme::FOOTER_CONTROL_SIZE + 0.5
        {
            return Err(format!(
                "the floating gear at y={:.1}..{:.1} is not at the {}pt corner margin",
                button_frame.origin.y,
                button_frame.origin.y + button_frame.size.height,
                margin
            ));
        }
        if button_frame.origin.y + button_frame.size.height > window_frame.size.height + 0.5 {
            return Err(format!(
                "the floating gear's top edge {:.1} exceeds the {:.1}pt panel",
                button_frame.origin.y + button_frame.size.height,
                window_frame.size.height
            ));
        }
    }
    if button_frame.origin.x + button_frame.size.width > window_frame.size.width + 0.5 {
        return Err(format!(
            "the gear's trailing edge {:.1} exceeds the {:.1}pt panel",
            button_frame.origin.x + button_frame.size.width,
            window_frame.size.width
        ));
    }
    // The overlap assertion only means something while the text is drawn: with the title off the
    // label is hidden, and it keeps no text frame of its own to stay clear of.
    let label_hidden: bool = msg_send![label, isHidden];
    if !label_hidden && rects_overlap(button_frame, label_frame) {
        return Err(format!(
            "the footer text and the gear overlap: text {:.1}..{:.1}, gear {:.1}..{:.1}",
            label_frame.origin.x,
            label_frame.origin.x + label_frame.size.width,
            button_frame.origin.x,
            button_frame.origin.x + button_frame.size.width
        ));
    }
    Ok(())
}

/// Smoke assertion over the real view tree: the document's bottom-most card keeps the room outside
/// itself that a selected card draws into. Returns that clearance in points, or `None` when the
/// overlay has no windows to lay out (the empty-state panel has no cards, so there is no ring to
/// clip).
///
/// The card viewport (the clip view) ends at the status footer, i.e. at the document's y = 0, and the
/// thumbnail layout's ring reaches `theme::OVERLAY_RING_INSET` outside its card. A card closer to the
/// document's bottom than that gets the ring clipped once the viewport is scrolled to the end -- the
/// "the footer band covers the selection" defect. Card frames are document coordinates, so this holds
/// at any offset and does not depend on the scroll position the smoke run happens to leave behind.
pub(crate) unsafe fn smoke_bottom_card_clears_the_selection_ring() -> Result<Option<f64>, String> {
    let Some(document) = card_document() else {
        return Err("the card document view does not exist".to_string());
    };
    let mut bottom = f64::INFINITY;
    let mut cards = 0usize;
    for card in card_views(document) {
        let frame: NSRect = msg_send![card, frame];
        bottom = bottom.min(frame.origin.y);
        cards += 1;
    }
    if cards == 0 {
        // Windows without cards is the layout failing to build, not an empty overlay; only a genuinely
        // windowless run may skip the measurement.
        let windows = with_tab_state(|state| state.as_ref().map_or(0, |state| state.windows.len()));
        return if windows == 0 {
            Ok(None)
        } else {
            Err(format!(
                "the card document holds no cards although {windows} windows are laid out"
            ))
        };
    }
    let outside = crate::theme::OVERLAY_RING_INSET;
    if bottom + 1e-6 < outside {
        return Err(format!(
            "the bottom-most card sits {bottom:.1}pt above the viewport's bottom edge, less than \
             the {outside:.1}pt the thumbnail layout's ring draws outside it"
        ));
    }
    Ok(Some(bottom))
}

/// Smoke assertion over the real view tree: the selected card sits fully inside the card viewport.
/// Returns its clearance from the viewport's bottom edge.
///
/// The viewport renders one row past its own bottom edge as the scroll teaser, so a selection in that
/// row is drawn but cut off by the viewport's edge (the status footer) -- its card body and the
/// selection ring's bottom edge included. A selection change must scroll it into view; see
/// `refresh_after_selection_change`. The clip view's `bounds` is the visible band in document
/// coordinates, which is also the coordinate space of the cards' frames.
pub(crate) unsafe fn smoke_selected_card_is_fully_visible() -> Result<f64, String> {
    let (Some(container), Some(document)) = (overlay_container_ptr(), card_document()) else {
        return Err("the overlay view tree does not exist".to_string());
    };
    let Some(selected) = with_tab_state(|state| state.as_ref().map(|state| state.selected)) else {
        return Err("the switcher has no selected window".to_string());
    };
    let visible: NSRect = msg_send![container, bounds];
    let visible_bottom = visible.origin.y;
    let visible_top = visible.origin.y + visible.size.height;
    for card in card_views(document) {
        if get_card_index(card) != Some(selected) {
            continue;
        }
        let frame: NSRect = msg_send![card, frame];
        if frame.origin.y + 1e-6 < visible_bottom {
            return Err(format!(
                "the selected card is cut off at the viewport's bottom edge: its frame starts at \
                 {:.1} but the viewport starts at {visible_bottom:.1} ({:.1}pt hidden)",
                frame.origin.y,
                visible_bottom - frame.origin.y
            ));
        }
        let card_top = frame.origin.y + frame.size.height;
        if card_top > visible_top + 1e-6 {
            return Err(format!(
                "the selected card is cut off at the viewport's top edge: it ends at {card_top:.1} \
                 but the viewport ends at {visible_top:.1} ({:.1}pt hidden)",
                card_top - visible_top
            ));
        }
        return Ok(frame.origin.y - visible_bottom);
    }
    Err(format!(
        "the card document holds no card for the selected index {selected}"
    ))
}

pub(crate) fn set_card_index(view: *mut AnyObject, idx: usize) {
    let mut map = CARD_INDEX_MAP.lock().unwrap();
    map.insert(view as usize, idx);
}

fn card_key(view: *mut AnyObject) -> Option<WindowKey> {
    CARD_KEY_MAP.lock().unwrap().get(&(view as usize)).copied()
}

fn set_card_key(view: *mut AnyObject, key: WindowKey) {
    CARD_KEY_MAP.lock().unwrap().insert(view as usize, key);
}

fn set_card_signature(view: *mut AnyObject, signature: CardSignature) {
    CARD_SIGNATURES
        .lock()
        .unwrap()
        .insert(view as usize, signature);
}

fn set_card_plan(view: *mut AnyObject, plan: CardPlan) {
    CARD_PLANS.lock().unwrap().insert(view as usize, plan);
}

fn card_plan_for(view: *mut AnyObject) -> Option<CardPlan> {
    CARD_PLANS.lock().unwrap().get(&(view as usize)).cloned()
}

fn card_signature_for(view: *mut AnyObject) -> Option<CardSignature> {
    CARD_SIGNATURES
        .lock()
        .unwrap()
        .get(&(view as usize))
        .cloned()
}

/// After an in-place preview refresh, sync the displayed frame's version into the
/// signature so the next summon skips a redundant Replace rebuild (a newer frame
/// landing in between leaves the signature one version behind -- at most one extra
/// rebuild, always self-correcting).
fn sync_card_signature_epoch(view: *mut AnyObject, epoch: u64) {
    let mut signatures = CARD_SIGNATURES.lock().unwrap();
    if let Some(signature) = signatures.get_mut(&(view as usize)) {
        signature.thumb_epoch = epoch;
    }
}

pub(crate) fn remove_card_index(view: *mut AnyObject) {
    let mut map = CARD_INDEX_MAP.lock().unwrap();
    map.remove(&(view as usize));
    CARD_KEY_MAP.lock().unwrap().remove(&(view as usize));
    CARD_SIGNATURES.lock().unwrap().remove(&(view as usize));
    CARD_PLANS.lock().unwrap().remove(&(view as usize));
}

pub(crate) fn clear_card_indices() {
    let mut map = CARD_INDEX_MAP.lock().unwrap();
    map.clear();
    CARD_KEY_MAP.lock().unwrap().clear();
    CARD_SIGNATURES.lock().unwrap().clear();
    CARD_PLANS.lock().unwrap().clear();
}

/// The current layout and view state, as one value.
///
/// Read through this rather than through several accessors: each accessor would be its own short
/// borrow, and a caller that needs two facts at once must see one consistent layout.
pub(crate) fn layout_snapshot() -> SwitcherLayout {
    with_tab_state(|state_opt| {
        let _guard = LayoutProjectionGuard::enter();
        state_opt
            .as_ref()
            .map(|state| state.layout.snapshot())
            .unwrap_or_default()
    })
}

/// Open or close the "the pointer has moved" gate that lets hover select a card.
fn set_mouse_moved(moved: bool) {
    with_tab_state(|state_opt| {
        if let Some(state) = state_opt.as_mut() {
            state.layout.hover.mouse_moved = moved;
        }
    });
}

/// Visible-range snapshot for thumbnail scheduling.
pub(crate) fn thumbnail_visible_range() -> Option<Range<usize>> {
    with_tab_state(|state_opt| {
        state_opt
            .as_ref()
            .and_then(|state| state.layout.flow.visible_range.clone())
    })
}

pub(crate) fn reset_thumbnail_visible_range() {
    with_tab_state(|state_opt| {
        if let Some(state) = state_opt.as_mut() {
            state.layout.flow.visible_range = None;
            state.layout.flow.row_ranges = None;
        }
    });
}

pub(crate) fn reset_thumbnail_scroll() {
    with_tab_state(|state_opt| {
        if let Some(state) = state_opt.as_mut() {
            state.layout.scroll = ScrollState::default();
            state.layout.flow.row_pitch = 1.0;
            state.layout.flow.capture_target_px_h = 0;
            state.layout.hover.scroller = ThumbnailScrollerHover::default();
        }
    });
    clear_thumbnail_scroll_drag();
    set_thumbnail_scroller_hover(false, false);
}

/// One-shot reset before a set-level (window added/removed) full rebuild: visible
/// range + scroll + navigation anchor. Called by window_refresh through the
/// OverlayPresenter hook (one-way triggering; it does not depend on this module).
pub(crate) fn reset_thumbnail_state() {
    reset_thumbnail_visible_range();
    reset_thumbnail_scroll();
    reset_thumbnail_nav_anchor();
}

fn thumbnail_scroller_alpha(viewport_hovered: bool, knob_hovered: bool, dragging: bool) -> f64 {
    if knob_hovered || dragging {
        0.58
    } else if viewport_hovered {
        0.42
    } else {
        0.26
    }
}

fn thumbnail_scroller_knob_contains(point_y: f64, geometry: ThumbnailScrollerGeometry) -> bool {
    point_y >= geometry.knob_y && point_y <= geometry.knob_y + geometry.knob_h
}

fn invalidate_thumbnail_scroller() {
    unsafe {
        if let Some(scroller) = thumbnail_scroller() {
            let _: () = msg_send![scroller.0, setNeedsDisplay: true];
        }
    }
}

fn set_thumbnail_scroller_hover(viewport: bool, knob: bool) {
    let next = ThumbnailScrollerHover { viewport, knob };
    let changed = with_tab_state(|state_opt| {
        let Some(state) = state_opt.as_mut() else {
            return false;
        };
        if state.layout.hover.scroller == next {
            return false;
        }
        state.layout.hover.scroller = next;
        true
    });
    if changed {
        invalidate_thumbnail_scroller();
    }
}

fn visible_range_for_scroll(
    rows: &[Range<usize>],
    max_rows: usize,
    row_pitch: f64,
    offset: f64,
) -> (Range<usize>, usize) {
    if rows.is_empty() || row_pitch <= 0.0 || !row_pitch.is_finite() {
        return (0..0, 0);
    }
    let viewport_rows = max_rows.max(1).min(rows.len());
    let max_row_start = rows.len().saturating_sub(viewport_rows);
    let row_start = (offset.max(0.0) / row_pitch).floor() as usize;
    let row_start = row_start.min(max_row_start);
    // The overflowing viewport intentionally exposes a clipped teaser row at
    // every non-terminal position, including exact row boundaries.
    let has_partial_row = row_start + viewport_rows < rows.len();
    let row_end = (row_start + viewport_rows + usize::from(has_partial_row)).min(rows.len());
    let visible = rows[row_start].start..rows[row_end - 1].end;
    (visible, row_start)
}

fn update_thumbnail_scroll_state(offset: f64) -> bool {
    with_tab_state(|state_opt| {
        let Some(state) = state_opt.as_mut() else {
            return false;
        };
        let rows = state.layout.flow.row_ranges.clone().unwrap_or_default();
        let max_rows = state.layout.flow.max_rows;
        let row_pitch = state.layout.flow.row_pitch;
        let (visible, row_start) = visible_range_for_scroll(&rows, max_rows, row_pitch, offset);
        let changed = state.layout.flow.visible_range.as_ref() != Some(&visible);
        state.layout.flow.visible_range = Some(visible);
        state.layout.scroll.row = row_start;
        changed
    })
}

unsafe fn apply_thumbnail_clip_offset() {
    let Some(container) = (*CONTAINER.lock().unwrap()).map(|container| container.0) else {
        return;
    };
    let bounds: NSRect = msg_send![container, bounds];
    let (requested_max, document_h, offset) =
        with_tab_state(|state_opt| match state_opt.as_ref() {
            Some(state) => (
                state.layout.scroll.max_offset,
                state.layout.scroll.document_height,
                state.layout.scroll.offset,
            ),
            None => (0.0, 0.0, 0.0),
        });
    let legal_max = (document_h - bounds.size.height).max(0.0);
    let max_offset = if document_h > 0.0 {
        requested_max.min(legal_max)
    } else {
        requested_max
    };
    // AppKit's y axis grows upward: logical offset=0 is the document top, so bounds starts at max.
    let origin_y = (max_offset - offset).clamp(0.0, max_offset.max(0.0));
    let _: () = msg_send![
        container,
        setBoundsOrigin: NSPoint::new(bounds.origin.x, origin_y)
    ];
    let _: () = msg_send![container, setNeedsDisplay: true];
}

fn apply_thumbnail_scroll_offset() {
    let offset = with_tab_state(|state_opt| {
        state_opt
            .as_ref()
            .map_or(0.0, |state| state.layout.scroll.offset)
    });
    update_thumbnail_scroll_state(offset);
    unsafe {
        apply_thumbnail_clip_offset();
    }
    // Invalidate the content and thumb in the same offset update, otherwise wheel scrolling moves
    // only the content while the thumb stays at its old position.
    invalidate_thumbnail_scroller();
}

/// Bring the selected item into view; leave a user-scrolled viewport alone when it already contains it.
fn ensure_thumbnail_selection_visible(selected: usize) -> bool {
    with_tab_state(|state_opt| {
        let Some(state) = state_opt.as_mut() else {
            return false;
        };
        let layout = &mut state.layout;
        let Some(rows) = layout.flow.row_ranges.clone() else {
            return false;
        };
        let max_rows = layout.flow.max_rows.max(1);
        let Some(selected_row) = rows.iter().position(|range| range.contains(&selected)) else {
            return false;
        };
        let current = layout.scroll.row;
        let next = scroll_start_for_selection(current, selected_row, max_rows);
        let changed = next != current;
        layout.scroll.row = next;
        if changed {
            layout.scroll.offset = next as f64 * layout.flow.row_pitch;
        }
        changed
    })
}

/// Move only one row when selection crosses a viewport edge, preserving one overlapping row.
fn scroll_start_for_selection(current: usize, selected_row: usize, max_rows: usize) -> usize {
    let max_rows = max_rows.max(1);
    if selected_row < current {
        selected_row
    } else if selected_row >= current + max_rows {
        selected_row + 1 - max_rows
    } else {
        current
    }
}

/// Move the thumbnail viewport by a point offset; both mouse wheels and trackpads use this path
/// for continuous scrolling.
fn scroll_thumbnail_by_offset(delta: f64) {
    if !delta.is_finite() || delta.abs() < f64::EPSILON {
        return;
    }
    let (current, max_offset) = with_tab_state(|state_opt| match state_opt.as_ref() {
        Some(state) => (state.layout.scroll.offset, state.layout.scroll.max_offset),
        None => (0.0, 0.0),
    });
    set_thumbnail_scroll_offset(current + delta, max_offset);
}

pub(crate) fn set_thumbnail_scroll_offset(next: f64, max_offset: f64) {
    if !next.is_finite() || !max_offset.is_finite() {
        return;
    }
    let Some(capture_target_px_h) = with_tab_state(|state_opt| {
        let state = state_opt.as_mut()?;
        let next = next.clamp(0.0, max_offset.max(0.0));
        if (next - state.layout.scroll.offset).abs() < f64::EPSILON {
            return None;
        }
        state.layout.scroll.offset = next;
        Some(state.layout.flow.capture_target_px_h)
    }) else {
        return;
    };
    let visible_changed = update_thumbnail_scroll_state(next);
    apply_thumbnail_scroll_offset();
    if visible_changed {
        let input = crate::theme::ThemeInput::current();
        if crate::theme::thumbnails_enabled(&input) {
            crate::thumbnail::refresh_for_summon(&input, capture_target_px_h);
        }
    }
    // Re-hit-test the stationary pointer about 50ms after scrolling stops, avoiding highlight
    // churn while cards pass under the cursor during a gesture.
    schedule_deferred_scroll_hover();
}

pub(crate) fn thumbnail_scroller_set_fraction_for_smoke(fraction: f64) {
    let max_offset = thumbnail_scroller_max_offset();
    set_thumbnail_scroll_offset(fraction.clamp(0.0, 1.0) * max_offset, max_offset);
}

pub(crate) fn thumbnail_scroller_max_offset() -> f64 {
    with_tab_state(|state_opt| {
        state_opt
            .as_ref()
            .map_or(0.0, |state| state.layout.scroll.max_offset)
    })
}

pub(crate) fn reset_thumbnail_nav_anchor() {
    with_tab_state(|state_opt| {
        if let Some(state) = state_opt.as_mut() {
            state.layout.hover.nav_anchor_x = None;
        }
    });
}

/// Reset the pointer-driven view state of one summon: the scrollbar hover, the drag, the "the
/// pointer has moved" gate and the vertical-navigation anchor, with no AppKit call in between.
fn reset_pointer_view_state() {
    with_tab_state(|state_opt| {
        if let Some(state) = state_opt.as_mut() {
            state.layout.hover.scroller = ThumbnailScrollerHover::default();
            state.layout.scroll.drag = None;
            state.layout.hover.mouse_moved = false;
            state.layout.hover.nav_anchor_x = None;
        }
    });
}

fn clear_thumbnail_scroll_drag() {
    with_tab_state(|state_opt| {
        if let Some(state) = state_opt.as_mut() {
            state.layout.scroll.drag = None;
        }
    });
}

fn horizontal_nav_index(selected: usize, len: usize, backward: bool) -> usize {
    if len == 0 {
        return 0;
    }
    let selected = selected.min(len - 1);
    if backward {
        selected.checked_sub(1).unwrap_or(len - 1)
    } else {
        (selected + 1) % len
    }
}

/// Sort the cached array by the latest MRU and use the exact `(pid,cgwid)` focus key when available.
/// If AX temporarily omitted that exact window, forward navigation starts at index 0 instead of
/// treating a stale same-app card as the current window.
fn prepare_first_summon(
    windows: &mut [WindowInfo],
    mru: &mut MruMap,
    backward: bool,
    frontmost_pid: Option<i32>,
    focus_key: Option<(i32, u32)>,
    now: Instant,
) -> usize {
    // Bump the frontmost window into MRU before the first frame so the initial ordering
    // matches the subsequent background refresh (whose summon-bump also writes the frontmost
    // window back) -- removing the visible re-order flank. Only write back when the exact
    // focus key (or the frontmost pid's representative window) is present.
    if let Some((pid, window_id)) = focus_key.or_else(|| {
        frontmost_pid.and_then(|pid| {
            windows
                .iter()
                .find(|w| w.pid == pid)
                .map(|w| (w.pid, w.window_id))
        })
    }) {
        bump_window_mru(mru, pid, window_id);
    }

    sort_windows_by_mru(windows, mru, now);

    for window in windows.iter_mut() {
        window.is_active = false;
    }
    let frontmost_index = match focus_key {
        Some(key) => windows
            .iter()
            .position(|window| (window.pid, window.window_id) == key)
            .or_else(|| frontmost_pid.and_then(|pid| windows.iter().position(|w| w.pid == pid))),
        None => frontmost_pid.and_then(|pid| windows.iter().position(|w| w.pid == pid)),
    };
    if let Some(index) = frontmost_index {
        // With an exact key, move only that window first so a wrong same-app sibling cannot act as the proxy.
        windows.swap(0, index);
        windows[0].is_active = true;
    } else if frontmost_pid.is_none() {
        // If the frontmost PID is unavailable, retain the sorted first item as the screen proxy.
        if let Some(first) = windows.first_mut() {
            first.is_active = true;
        }
    }

    if backward {
        windows.len().saturating_sub(1)
    } else if frontmost_pid.is_some() && frontmost_index.is_none() {
        0
    } else if windows.len() > 1 {
        1
    } else {
        0
    }
}

/// Fall back to the app name for windows that expose no title (e.g. Microsoft
/// To Do, whose custom title bar yields an empty AXTitle). Display-only: the
/// internal `window_title` stays empty so raise_ax_window can still match the
/// AX window by its empty title.
fn display_title<'a>(title: &'a str, app_name: &'a str) -> &'a str {
    if title.is_empty() {
        app_name
    } else {
        title
    }
}

/// The thumbnail card's caption text: with "show app name in cards" enabled the app name
/// precedes the window title, separated by " · " (the footer's separator). A titleless window,
/// or one whose title is textually identical to the app name (e.g. a Finder window), renders a
/// single copy so it never reads "App · App".
fn card_caption(title: &str, app_name: &str, show_app_name: bool) -> String {
    if show_app_name && !title.is_empty() && title != app_name {
        format!("{} · {}", app_name, title)
    } else {
        display_title(title, app_name).to_string()
    }
}

#[cfg(test)]
#[allow(clippy::items_after_test_module)]
mod tests {
    use super::card_caption;
    use super::card_reconcile_action;
    use super::cg_window_center_to_appkit_point;
    use super::delayed_order_out_should_hide;
    use super::display_title;
    use super::edge_row_nav_index;
    use super::horizontal_nav_index;
    use super::no_footer_bottom_slack;
    use super::prepare_first_summon;
    use super::scroll_start_for_selection;
    use super::thumbnail_scroll_offset_for_drag;
    use super::thumbnail_scroller_alpha;
    use super::thumbnail_scroller_geometry;
    use super::thumbnail_scroller_knob_contains;
    use super::vertical_nav_index;
    use super::CardLayout;
    use super::CardPlan;
    use super::CardReconcileAction;
    use super::CardSignature;
    use super::CARD_AREA_TOP_INSET;
    use crate::smoke_verdict::smoke_runner;
    use crate::window_collector::{MruMap, WindowInfo};
    use objc2_foundation::{NSPoint, NSRect, NSSize};
    use std::time::Instant;

    /// Build one row of rects: fixed y, sequential x (width 100, gap 10).
    fn row(indices: &[usize], y: f64) -> Vec<(usize, f64, f64, f64)> {
        indices
            .iter()
            .enumerate()
            .map(|(n, &i)| (i, n as f64 * 110.0, y, 100.0))
            .collect()
    }

    /// With the footer band absent the card area keeps the same room below its last row that it
    /// keeps above its first one, or the panel's whitespace reads lopsided. The band is pinned in
    /// both states through `theme::set_test_footer_band`, the band's own test hook: the fixture's
    /// footer size would otherwise make this depend on the on-disk config.
    #[test]
    fn the_no_footer_bottom_room_matches_the_card_areas_top_inset() {
        let input = crate::theme::ThemeInput::current();
        crate::theme::set_test_footer_band(Some(crate::theme::FOOTER_CONTROL_MIN_H));
        let with_band = no_footer_bottom_slack(&input);
        crate::theme::set_test_footer_band(Some(0.0));
        let without_band = no_footer_bottom_slack(&input);
        crate::theme::set_test_footer_band(None);

        assert_eq!(
            with_band, 0.0,
            "the footer band already holds the card area off the panel's bottom edge"
        );
        assert_eq!(
            crate::theme::THUMB_BOTTOM_INSET + without_band,
            CARD_AREA_TOP_INSET,
            "with the band gone the bottom room must match the area's top inset"
        );
        assert!(
            crate::theme::THUMB_BOTTOM_INSET + without_band >= crate::theme::OVERLAY_RING_INSET,
            "the widened room must still cover the selection ring's outward reach"
        );
    }

    fn signature(title: &str) -> CardSignature {
        CardSignature {
            app_name: "App".into(),
            window_title: title.into(),
            icon_path: None,
            minimized: false,
            app_hidden: false,
            fullscreen: false,
            on_other_desktop: false,
            theme_dark: false,
            card_width_bits: 100.0f64.to_bits(),
            card_height_bits: 100.0f64.to_bits(),
            card_radius_bits: 12.0f64.to_bits(),
            title_font_bits: 13.0f64.to_bits(),
            app_name_font_bits: 13.0f64.to_bits(),
            thumbnail_layout: true,
            show_app_name_in_cards: false,
            thumbnail_capture_allowed: true,
            thumb_epoch: 0,
        }
    }

    #[test]
    fn card_reconcile_action_only_replaces_changed_content() {
        let current = signature("same");
        assert_eq!(
            card_reconcile_action(Some(&current), &signature("same")),
            CardReconcileAction::Reuse
        );
        assert_eq!(
            card_reconcile_action(Some(&current), &signature("changed")),
            CardReconcileAction::Replace
        );
        assert_eq!(
            card_reconcile_action(None, &signature("new")),
            CardReconcileAction::Create
        );
    }

    #[test]
    fn card_reconcile_action_replaces_when_only_the_hidden_flag_changed() {
        // Reuse would keep the old visibility badge: `app_hidden` drives the eye-slash badge and
        // must be part of the signature even when every other field is equal.
        let current = signature("same");
        let mut hidden = signature("same");
        hidden.app_hidden = true;
        assert_eq!(
            card_reconcile_action(Some(&current), &hidden),
            CardReconcileAction::Replace
        );
    }

    #[test]
    fn card_reconcile_action_replaces_when_only_the_frame_epoch_advanced() {
        // The cached frame was replaced while the overlay was closed (seed -> real /
        // activation refresh / appearance recapture): with every other field equal,
        // the frame version alone must still force a Replace, or the reuse path
        // keeps showing the stale image forever.
        let mut painted = signature("same");
        painted.thumb_epoch = 3;
        let mut current = signature("same");
        current.thumb_epoch = 3;
        assert_eq!(
            card_reconcile_action(Some(&painted), &current),
            CardReconcileAction::Reuse
        );
        current.thumb_epoch = 4;
        assert_eq!(
            card_reconcile_action(Some(&painted), &current),
            CardReconcileAction::Replace
        );
        // Cache emptied (LRU eviction / thumbnails off): the version falling back
        // to 0 must rebuild as well.
        current.thumb_epoch = 0;
        assert_eq!(
            card_reconcile_action(Some(&painted), &current),
            CardReconcileAction::Replace
        );
    }

    /// The thumbnail card lifts as one unit while selected, and the lift lives on the plan the
    /// card was built with -- the same value `refresh_highlight` moves the card root by.
    #[test]
    fn thumbnail_selection_lifts_the_whole_card_by_one_point() {
        let input = crate::theme::ThemeInput::current();
        let plan = CardPlan::new(300.0, 240.0, CardLayout::Thumbnail, &input);
        assert_eq!(plan.selected_lift_of(true), 1.0);
        assert_eq!(plan.selected_lift_of(false), 0.0);
        // The icon-only card marks its icon instead and keeps the card still.
        let icon_only = CardPlan::new(300.0, 240.0, CardLayout::IconOnly, &input);
        assert_eq!(icon_only.selected_lift_of(true), 0.0);
    }

    #[test]
    fn cg_window_center_converts_to_appkit_space_for_offset_display() {
        // When a shorter secondary display is bottom-aligned with a taller primary display,
        // its AppKit y origin is above the primary's; comparing CG y directly would misroute
        // an upper secondary window to the primary or trigger the primary fallback.
        let primary = NSRect::new(NSPoint::new(0.0, 0.0), NSSize::new(1512.0, 1440.0));
        let secondary = NSRect::new(NSPoint::new(1512.0, 458.0), NSSize::new(2560.0, 982.0));
        let center = cg_window_center_to_appkit_point((1512.0, 0.0, 1000.0, 400.0), primary);

        assert_eq!(center.x, 2012.0);
        assert_eq!(center.y, 1240.0);
        assert!(center.x >= secondary.origin.x);
        assert!(center.x <= secondary.origin.x + secondary.size.width);
        assert!(center.y >= secondary.origin.y);
        assert!(center.y <= secondary.origin.y + secondary.size.height);
    }

    #[test]
    fn thumbnail_scroller_geometry_has_a_real_drag_travel() {
        let top = thumbnail_scroller_geometry(100.0, 100.0, 0.0).unwrap();
        let bottom = thumbnail_scroller_geometry(100.0, 100.0, 100.0).unwrap();
        assert!(top.knob_h < 96.0);
        assert!(top.thumb_travel > 0.0);
        assert!(top.knob_y > bottom.knob_y);
        assert!((bottom.knob_y - 22.0).abs() < 1e-9);
        assert!((top.knob_y + top.knob_h - 78.0).abs() < 1e-9);
    }

    #[test]
    fn thumbnail_scroller_thumb_length_uses_the_shared_proportion() {
        // Phase 2 unified the thumb length on `usable_track * visible / total`. Here the track is
        // `200 - 2*edge` and the total is `track_h + max_offset`, so the thumb is `156 * 200 / 250`
        // rather than the old `156^2 / 206`.
        let geometry = thumbnail_scroller_geometry(200.0, 50.0, 0.0).unwrap();
        let track = 200.0 - 22.0 * 2.0;
        let expected = track * 200.0 / (200.0 + 50.0);
        assert!((geometry.knob_h - expected).abs() < 1e-9);
    }

    #[test]
    fn thumbnail_scroller_geometry_rejects_no_overflow() {
        assert!(thumbnail_scroller_geometry(100.0, 0.0, 0.0).is_none());
        assert!(thumbnail_scroller_geometry(0.0, 10.0, 0.0).is_none());
    }

    #[test]
    fn thumbnail_scroller_drag_maps_and_clamps_offset() {
        assert_eq!(
            thumbnail_scroll_offset_for_drag(0.0, 50.0, 25.0, 100.0, 50.0),
            50.0
        );
        assert_eq!(
            thumbnail_scroll_offset_for_drag(20.0, 50.0, 200.0, 100.0, 50.0),
            0.0
        );
        assert_eq!(
            thumbnail_scroll_offset_for_drag(80.0, 50.0, -200.0, 100.0, 50.0),
            100.0
        );
    }

    #[test]
    fn thumbnail_scroller_alpha_matches_html_hover_levels() {
        assert_eq!(thumbnail_scroller_alpha(false, false, false), 0.26);
        assert_eq!(thumbnail_scroller_alpha(true, false, false), 0.42);
        assert_eq!(thumbnail_scroller_alpha(true, true, false), 0.58);
        assert_eq!(thumbnail_scroller_alpha(false, false, true), 0.58);
    }

    #[test]
    fn thumbnail_scroller_knob_hit_test_uses_capsule_bounds() {
        let geometry = thumbnail_scroller_geometry(100.0, 100.0, 0.0).unwrap();
        assert!(thumbnail_scroller_knob_contains(geometry.knob_y, geometry));
        assert!(thumbnail_scroller_knob_contains(
            geometry.knob_y + geometry.knob_h,
            geometry
        ));
        assert!(!thumbnail_scroller_knob_contains(
            geometry.knob_y - 0.1,
            geometry
        ));
    }

    #[test]
    fn horizontal_navigation_wraps_in_both_directions() {
        assert_eq!(horizontal_nav_index(0, 5, false), 1);
        assert_eq!(horizontal_nav_index(4, 5, false), 0);
        assert_eq!(horizontal_nav_index(4, 5, true), 3);
        assert_eq!(horizontal_nav_index(0, 5, true), 4);
        assert_eq!(horizontal_nav_index(0, 0, true), 0);
    }

    #[test]
    fn first_summon_reorders_before_selecting_the_next_window() {
        fn window(pid: i32, window_id: u32) -> WindowInfo {
            WindowInfo {
                pid,
                window_id,
                app_name: format!("App {pid}"),
                window_title: format!("Window {window_id}"),
                icon_path: None,
                is_active: false,
                minimized: false,
                app_hidden: false,
                fullscreen: false,
                on_other_desktop: false,
                bounds: (0.0, 0.0, 100.0, 100.0),
                state: Default::default(),
            }
        }

        let now = Instant::now();
        let mut mru = MruMap::new();
        mru.insert((1, 100), now - std::time::Duration::from_secs(2));
        mru.insert((2, 200), now - std::time::Duration::from_secs(1));
        let mut windows = vec![window(1, 100), window(2, 200)];

        let selected = prepare_first_summon(&mut windows, &mut mru, false, Some(2), None, now);

        assert_eq!((windows[0].pid, windows[0].window_id), (2, 200));
        assert_eq!((windows[1].pid, windows[1].window_id), (1, 100));
        assert_eq!(selected, 1);
        assert_eq!(
            (windows[selected].pid, windows[selected].window_id),
            (1, 100)
        );
        assert!(windows[0].is_active);
        assert!(!windows[1].is_active);
    }

    #[test]
    fn first_summon_starts_at_zero_when_frontmost_card_is_missing() {
        fn window(pid: i32, window_id: u32) -> WindowInfo {
            WindowInfo {
                pid,
                window_id,
                app_name: format!("App {pid}"),
                window_title: format!("Window {window_id}"),
                icon_path: None,
                is_active: true,
                minimized: false,
                app_hidden: false,
                fullscreen: false,
                on_other_desktop: false,
                bounds: (0.0, 0.0, 100.0, 100.0),
                state: Default::default(),
            }
        }

        let now = Instant::now();
        let mut mru = MruMap::new();
        mru.insert((1, 100), now - std::time::Duration::from_secs(2));
        mru.insert((2, 200), now - std::time::Duration::from_secs(1));
        let mut windows = vec![window(1, 100), window(2, 200)];

        let selected = prepare_first_summon(&mut windows, &mut mru, false, Some(9), None, now);

        assert_eq!(selected, 0);
        assert_eq!((windows[0].pid, windows[0].window_id), (2, 200));
        assert!(!windows.iter().any(|window| window.is_active));
    }

    #[test]
    fn first_summon_keeps_last_card_for_reverse_navigation() {
        fn window(pid: i32, window_id: u32) -> WindowInfo {
            WindowInfo {
                pid,
                window_id,
                app_name: format!("App {pid}"),
                window_title: format!("Window {window_id}"),
                icon_path: None,
                is_active: false,
                minimized: false,
                app_hidden: false,
                fullscreen: false,
                on_other_desktop: false,
                bounds: (0.0, 0.0, 100.0, 100.0),
                state: Default::default(),
            }
        }

        let now = Instant::now();
        let mut windows = vec![window(1, 100), window(2, 200)];
        let selected =
            prepare_first_summon(&mut windows, &mut MruMap::new(), true, Some(9), None, now);

        assert_eq!(selected, windows.len() - 1);
    }

    #[test]
    fn first_summon_uses_exact_focus_key_not_same_pid_proxy() {
        fn window(pid: i32, window_id: u32) -> WindowInfo {
            WindowInfo {
                pid,
                window_id,
                app_name: format!("App {pid}"),
                window_title: format!("Window {window_id}"),
                icon_path: None,
                is_active: false,
                minimized: false,
                app_hidden: false,
                fullscreen: false,
                on_other_desktop: false,
                bounds: (0.0, 0.0, 100.0, 100.0),
                state: Default::default(),
            }
        }

        let now = Instant::now();
        let mut mru = MruMap::new();
        mru.insert((1, 100), now - std::time::Duration::from_secs(2));
        mru.insert((1, 101), now - std::time::Duration::from_secs(1));
        let mut windows = vec![window(1, 100), window(1, 101)];

        let selected =
            prepare_first_summon(&mut windows, &mut mru, false, Some(1), Some((1, 101)), now);

        assert_eq!((windows[0].pid, windows[0].window_id), (1, 101));
        assert_eq!(selected, 1);
        assert_eq!(
            (windows[selected].pid, windows[selected].window_id),
            (1, 100)
        );
    }

    #[test]
    fn first_summon_falls_back_to_frontmost_pid_window_when_exact_key_is_missing() {
        fn window(pid: i32, window_id: u32) -> WindowInfo {
            WindowInfo {
                pid,
                window_id,
                app_name: format!("App {pid}"),
                window_title: format!("Window {window_id}"),
                icon_path: None,
                is_active: true,
                minimized: false,
                app_hidden: false,
                fullscreen: false,
                on_other_desktop: false,
                bounds: (0.0, 0.0, 100.0, 100.0),
                state: Default::default(),
            }
        }

        let now = Instant::now();
        let mut windows = vec![window(1, 100), window(1, 101)];
        let mut mru = MruMap::new();

        let selected =
            prepare_first_summon(&mut windows, &mut mru, false, Some(1), Some((1, 999)), now);

        // focus_key=(1,999) is missing, so we fall back to the frontmost pid's (1) representative
        // window (1,100): moved to the front and marked active, selection advances to the next
        // card. This removes the "exact window missing -> stuck at index 0 with no highlight"
        // dead state.
        assert_eq!(selected, 1);
        assert_eq!((windows[0].pid, windows[0].window_id), (1, 100));
        assert!(windows[0].is_active);
        assert!(!windows[1].is_active);
    }

    #[test]
    fn selection_scrolls_one_row_with_overlap_at_viewport_edges() {
        assert_eq!(scroll_start_for_selection(0, 0, 3), 0);
        assert_eq!(scroll_start_for_selection(0, 2, 3), 0);
        assert_eq!(scroll_start_for_selection(0, 3, 3), 1);
        assert_eq!(scroll_start_for_selection(1, 6, 3), 4);
        assert_eq!(scroll_start_for_selection(4, 3, 3), 3);
        assert_eq!(scroll_start_for_selection(4, 5, 3), 4);
    }

    #[test]
    fn vertical_nav_picks_closest_center_in_adjacent_row() {
        // Rows of 3 / 4 / 2 -- the typical flow shape.
        let mut rects = row(&[0, 1, 2], 200.0);
        rects.extend(row(&[3, 4, 5, 6], 100.0));
        rects.extend(row(&[7, 8], 0.0));

        // From 1 (center 160) down: row-2 centers 110/220/330/440 -> nearest is 4.
        assert_eq!(vertical_nav_index(&rects, 1, false, 160.0), Some(4));
        // From 4 (center 220) up: back to 1 (160 beats 110/330).
        assert_eq!(vertical_nav_index(&rects, 4, true, 160.0), Some(1));
        // From 0 (center 50) down: nearest is 3 (110).
        assert_eq!(vertical_nav_index(&rects, 0, false, 50.0), Some(3));
        // From 6 (center 440) down: nearest in the last row is 8 (160).
        assert_eq!(vertical_nav_index(&rects, 6, false, 380.0), Some(8));
        // Retaining card 6's x anchor (380) makes 8 -> up return to 6 instead of
        // drifting toward card 4 from card 8's current center.
        assert_eq!(vertical_nav_index(&rects, 8, true, 380.0), Some(6));
    }

    #[test]
    fn vertical_nav_no_adjacent_row_is_no_op() {
        let mut rects = row(&[0, 1], 100.0);
        rects.extend(row(&[2, 3], 0.0));
        // Already on the top row: no row above -> None (edge = no-op).
        assert_eq!(vertical_nav_index(&rects, 0, true, 50.0), None);
        assert_eq!(vertical_nav_index(&rects, 1, true, 160.0), None);
        // Already on the bottom row: no row below -> None.
        assert_eq!(vertical_nav_index(&rects, 2, false, 50.0), None);
        // A single row yields None both ways.
        let single = row(&[0, 1, 2], 100.0);
        assert_eq!(vertical_nav_index(&single, 1, true, 160.0), None);
        assert_eq!(vertical_nav_index(&single, 1, false, 160.0), None);
    }

    #[test]
    fn vertical_nav_unknown_current_is_no_op() {
        // A current index absent from rects (defensive) -> None.
        let rects = row(&[0, 1], 100.0);
        assert_eq!(vertical_nav_index(&rects, 99, true, 0.0), None);
    }

    #[test]
    fn page_edge_navigation_uses_the_same_horizontal_anchor() {
        let mut rects = row(&[4, 5, 6], 100.0);
        rects.extend(row(&[7, 8], 0.0));
        assert_eq!(edge_row_nav_index(&rects, true, 260.0), Some(6));
        assert_eq!(edge_row_nav_index(&rects, false, 260.0), Some(8));
    }

    #[test]
    fn empty_title_gets_app_name() {
        // Empty titles only affect display; the stored title is untouched (see the fn doc:
        // raise_ax_window matches by the empty title).
        assert_eq!(display_title("", "Microsoft To Do"), "Microsoft To Do");
        assert_eq!(display_title("   ", "Notes"), "   "); // whitespace is not empty
    }

    #[test]
    fn remove_window_adjust_selection_keeps_a_sane_selection() {
        use super::remove_window_adjust_selection;
        // Closing something after the selection leaves it.
        assert_eq!(remove_window_adjust_selection(1, 3, 4), 1);
        // Closing something before it shifts back one (same window stays selected).
        assert_eq!(remove_window_adjust_selection(3, 1, 4), 2);
        // Closing the selection itself -> the next window (the same slot).
        assert_eq!(remove_window_adjust_selection(1, 1, 4), 1);
        // Closing the tail while it is selected -> clamps to the new tail.
        assert_eq!(remove_window_adjust_selection(4, 4, 4), 3);
        // Empty list -> 0.
        assert_eq!(remove_window_adjust_selection(0, 0, 0), 0);
    }

    #[test]
    fn non_empty_title_passes_through() {
        assert_eq!(display_title("Safari — Apple", "Safari"), "Safari — Apple");
        assert_eq!(display_title("x", "App"), "x");
    }

    #[test]
    fn caption_prepends_app_name_only_when_enabled() {
        assert_eq!(card_caption("Inbox", "Mail", false), "Inbox");
        assert_eq!(card_caption("Inbox", "Mail", true), "Mail · Inbox");
        // A titleless window never repeats the app name ("Mail · Mail").
        assert_eq!(card_caption("", "Mail", true), "Mail");
        assert_eq!(card_caption("", "Mail", false), "Mail");
        // An identical title and app name also render a single copy, with no separator
        // (e.g. a Finder window).
        assert_eq!(card_caption("Finder", "Finder", true), "Finder");
        assert_eq!(card_caption("Finder", "Finder", false), "Finder");
    }

    #[test]
    fn card_reconcile_action_replaces_when_the_caption_flag_changes() {
        // A toggle must rebuild the card: reuse never repaints the caption, so the old
        // title would linger.
        let mut painted = signature("same");
        painted.show_app_name_in_cards = false;
        let mut current = signature("same");
        current.show_app_name_in_cards = true;
        assert_eq!(
            card_reconcile_action(Some(&painted), &current),
            CardReconcileAction::Replace
        );
    }

    #[test]
    fn stale_delayed_order_out_does_not_hide_a_new_summon() {
        assert!(delayed_order_out_should_hide(false));
        assert!(!delayed_order_out_should_hide(true));
    }

    /// Run the real overlay summon path on the AppKit main thread in a child process.
    // SMOKE_CELL=M2 -- read by scripts/smoke-runners.sh, which refuses a runner
    // without exactly one declaration. Summons the real overlay panel.
    // SMOKE_DISTURBS=focus
    #[test]
    #[ignore]
    fn overlay_runtime_smoke() {
        smoke_runner!("overlay_runtime_smoke", 1, {
            // The child is the process that ran the assertions, so its recorded verdict is
            // what this parent reports; it never infers one from the exit status.
            crate::smoke_verdict::run_smoke_child("overlay_runtime_smoke", &["--smoke-overlay"]);
        });
    }
}

/// Create a simple (non-attributed) NSTextField label, constrained to `container_width`,
/// centered horizontally, and vertically centered using the font's real line height. The fixed
/// width is important: long text must be tail-truncated inside the card instead of sizeToFit
/// letting it cross the card boundary and overlap the next card.
pub(crate) unsafe fn make_centered_label(
    text: &str,
    font: *mut AnyObject,
    color: *mut AnyObject,
    y: f64,
    container_width: f64,
    height: f64,
) -> *mut AnyObject {
    make_centered_label_with_class(
        text,
        font,
        color,
        y,
        container_width,
        height,
        class!(NSTextField) as *const _ as *mut AnyObject,
    )
}

/// The same label on a chosen class: the switcher's own text uses `glass::vibrant_label_class()` so
/// AppKit treats it as vibrant content over the material, while labels that sit on our own opaque
/// surfaces (the letter avatar on its filled square) keep the plain `NSTextField`.
#[allow(clippy::too_many_arguments)]
pub(crate) unsafe fn make_centered_label_with_class(
    text: &str,
    font: *mut AnyObject,
    color: *mut AnyObject,
    y: f64,
    container_width: f64,
    height: f64,
    label_class: *mut AnyObject,
) -> *mut AnyObject {
    let ns_str = make_nsstring(text);
    // Create with a wide enough frame
    let init_frame = NSRect::new(NSPoint::new(0.0, y), NSSize::new(container_width, height));
    let label: *mut AnyObject = msg_send![label_class, alloc];
    let label: *mut AnyObject = msg_send![label, initWithFrame: init_frame];
    let _: () = msg_send![label, setStringValue: ns_str];
    CFRelease(ns_str as *const c_void);
    let _: () = msg_send![label, setBezeled: false];
    let _: () = msg_send![label, setDrawsBackground: false];
    let _: () = msg_send![label, setEditable: false];
    let _: () = msg_send![label, setSelectable: false];
    let _: () = msg_send![label, setUsesSingleLineMode: true];
    let _: () = msg_send![label, setAlignment: 1isize]; // NSTextAlignmentCenter
    let _: () = msg_send![label, setFont: font];
    let _: () = msg_send![label, setTextColor: color];
    // Keep the label inside its container and truncate at the trailing edge when needed.
    let _: () = msg_send![label, setLineBreakMode: 4isize]; // NSLineBreakByTruncatingTail
    let ascender: f64 = msg_send![font, ascender];
    let descender: f64 = msg_send![font, descender];
    let line_h = (ascender - descender + 1.0).max(11.0).min(height.max(1.0));
    let centered_y = y + (height - line_h) / 2.0;
    let _: () = msg_send![label, setFrame: NSRect::new(
        NSPoint::new(0.0, centered_y),
        NSSize::new(container_width.max(1.0), line_h)
    )];
    label
}

/// Complete the visible fast raise immediately, then enqueue the AX focus backstop.
///
/// `on_other_desktop` marks a card whose window lives on another macOS desktop. It uses the *same*
/// exact-window front-switch as an ordinary card, because that call is what moves the Space: both
/// reference implementations rely on it for a cross-Space target (`_SLPSSetFrontProcessWithOptions`
/// with the window id and the userGenerated mode; AltTab states it "also makes macOS switch to a
/// Space showing it", and BetterCmdTab keeps it as the menu-bar-correct cross-Space fallback after
/// rejecting `CGSManagedDisplaySetCurrentSpace` for skipping the Space-transition machinery). An
/// earlier version of this code skipped it here and fronted the app with
/// `NSRunningApplication.activateWithOptions:` alone -- macOS refuses that activation in some states
/// (observed: `activateWithOptions=false` with the target window never becoming frontmost), which
/// left the card doing nothing at all.
///
/// The job then waits for the window to become part of the active desktop (fronting the app is its
/// own retry) before the AX phase lands the exact window.
///
/// Returns the raise generation, whose exact focus arrival can be observed through the window
/// collector's delivery record. Zero means no exact window raise was armed.
pub(crate) fn activate_and_raise(
    pid: i32,
    cgwid: u32,
    minimized: bool,
    on_other_desktop: bool,
) -> u64 {
    let activation_started = Instant::now();
    // Allocate this raise's generation and arm its focus-arrival boundary before anything acts: the
    // front-switch below runs in this call, and the WindowServer notification it triggers is captured
    // while it runs -- timestamping the boundary afterwards would discard this raise's own arrival.
    let raise_generation = crate::window_collector::begin_raise(pid, cgwid);
    window_server::note_own_focus(pid, cgwid);
    // A same-app window switch produces no app-activation notification and its 808
    // is silenced as an own-focus echo, so schedule the thumbnail arrival refresh
    // right here; cross-app switches short-circuit inside (frontmost precondition
    // fails) and keep using the notification-driven refresh chain.
    crate::thumbnail::refresh_after_same_app_switch(pid, cgwid);

    // Native-fullscreen cards have minimized=false and use the exact-CGWindowID SLPS raise and
    // AXRaise backstop below; only AXMinimized=true takes the restore path and skips the immediate
    // raise.
    //
    // A cross-desktop card fronts its app here instead: when macOS accepts `activateWithOptions:`
    // that switch is the one that lands, while the exact-window SLPS raise is the rescue for the
    // states where activation is refused (`activateWithOptions=false`, observed in the user's log)
    // -- so the job applies that second, and only if the window has not joined the active desktop.
    // The order is the A2 scenario's, which asserts which of the two moved the Space.
    let activation = if on_other_desktop {
        // A development switch suppresses this so the exact-window front-switch rescue can be
        // exercised on its own (macOS refusing `activateWithOptions:` is not reproducible on demand,
        // and that refusal is exactly the state the rescue exists for).
        let (activated, api) = if crate::dev_flags::enabled("other-desktop-no-activation") {
            log_debug!(
                "[raise] other-desktop front skipped by --other-desktop-no-activation: pid={}",
                pid
            );
            (false, crate::window_collector::ActivationApi::WithOptions)
        } else {
            let request = crate::window_collector::ActivationApiRequest::parse(
                crate::dev_flags::value("activation-api").as_deref(),
            );
            crate::window_collector::activate_pid_with_api(pid, request)
        };
        log_debug!(
            "[raise] other-desktop front: pid={} cgwid={} minimized={} api={:?} activated={} elapsed={}ms",
            pid,
            cgwid,
            minimized,
            api,
            activated,
            activation_started.elapsed().as_millis()
        );
        activated
    } else {
        false
    };
    let fast_path_ok = if on_other_desktop || minimized {
        // A cross-desktop card's Space is moved by the job's front; a minimized window takes the
        // restore path there too, so neither applies the immediate raise.
        false
    } else {
        let fast_started = Instant::now();
        let (slps_ok, click_ok) = raise_window_fast(pid, cgwid);
        log_debug!(
            "[raise] precise fast: pid={} cgwid={} slps={} click={} elapsed={}ms total={}ms",
            pid,
            cgwid,
            slps_ok,
            click_ok,
            fast_started.elapsed().as_millis(),
            activation_started.elapsed().as_millis()
        );
        slps_ok && click_ok
    };

    // The generation and its focus-arrival boundary are allocated *before* the enqueue: the
    // front-switch below has already run by now, and its own notification must still count as this
    // raise's arrival.
    let generation = raise_window_ax_async(
        pid,
        cgwid,
        minimized,
        fast_path_ok,
        on_other_desktop,
        activation,
        raise_generation,
    );
    // Delivery is recorded by the main-thread drain *after* it performs its action, never here: this
    // runs while the panel is being dismissed, and the evidence read (an AX round trip plus the
    // WindowServer's ordered on-screen list) is main-thread work at the moment the commit and the
    // keystroke display need the main thread. Recording here also produced a false "delivered" before
    // the raise had run, which is how the window ended up not coming forward.
    log_debug!(
        "[raise] activation enqueued: pid={} cgwid={} minimized={} other_desktop={} gen={} total={}ms",
        pid,
        cgwid,
        minimized,
        on_other_desktop,
        generation,
        activation_started.elapsed().as_millis()
    );
    generation
}

/// `input` is the caller's transaction snapshot. An independent entry (a timer, a notification)
/// samples once and calls this; a render step hands over the snapshot it is already building from,
/// so the footer cannot describe a different configuration from the panel around it.
pub(crate) fn update_status_label(input: &crate::theme::ThemeInput) {
    unsafe {
        let status_label = match *STATUS_LABEL.lock().unwrap() {
            Some(l) => l.0,
            None => return,
        };
        // `Some(None)` means "the footer title is turned off": the label is hidden but keeps its
        // frame, so the gear's reserve and every frame-based assertion keep their meaning.
        let Some(status_text) = with_tab_state(|state_opt| {
            let state = state_opt.as_ref()?;
            // status_text is the long app/window title line below the cards; with an empty window
            // list it shows the "no windows to switch" hint (the empty-overlay state).
            if state.windows.is_empty() {
                // The hint is a state message, not a window title, so the switch does not hide it:
                // an empty panel would otherwise carry no explanation at all.
                return Some(Some(t("overlay.no_windows")));
            }
            if !crate::theme::show_footer_title(input) {
                return Some(None);
            }
            let selected = state.selected;
            Some(Some(match state.windows.get(selected) {
                Some(w) if w.window_title.is_empty() => {
                    display_title(&w.window_title, &w.app_name).to_string()
                }
                Some(w) => format!(
                    "{} · {}",
                    display_title(&w.window_title, &w.app_name),
                    w.app_name
                ),
                None => String::new(),
            }))
        }) else {
            return;
        };
        let title_visible = status_text.is_some();
        let status_text = status_text.unwrap_or_default();

        let colors = crate::theme::colors_from(input, input.dark);
        let footer_h = footer_band_h(input);
        // The panel's own rect: the window is the padded (elevation) rect, so its frame is NOT the
        // panel size the corner geometry must be computed against. The clip view sits directly above
        // the footer band and carries the panel's width, so panel height = viewport height + band.
        let (container_w, panel_h) = {
            let container = CONTAINER.lock().unwrap();
            let c = container.unwrap().0;
            let f: NSRect = msg_send![c, frame];
            (f.size.width, f.size.height + footer_band_h(input))
        };
        if !title_visible {
            // No title: the band is gone too, so there is no text frame to place. The gear still has
            // to be laid out -- it now sits in the panel's bottom-right corner.
            let _: () = msg_send![status_label, setHidden: true];
            footer_settings::layout_and_repaint(input, NSSize::new(container_w, panel_h));
            return;
        }
        let status_font: *mut AnyObject = {
            let status_bar_weight = CONFIG.read().unwrap().fonts.status_bar_weight;
            msg_send![class!(NSFont), systemFontOfSize: status_bar_text_size(input), weight: status_bar_weight]
        };
        let status_color = hex_to_ns_color(colors.status_bar_text);
        let ns_stat = make_nsstring(&status_text);
        let _: () = msg_send![status_label, setStringValue: ns_stat];
        CFRelease(ns_stat as *const c_void);
        let _: () = msg_send![status_label, setHidden: false];
        let _: () = msg_send![status_label, setFont: status_font];
        let _: () = msg_send![status_label, setTextColor: status_color];
        // Keep a fixed visual frame so native tail truncation is based on the actual font and
        // available width. Manual ASCII/CJK width estimates made long titles overflow or cut
        // Unicode grapheme clusters.
        let _: () = msg_send![status_label, setUsesSingleLineMode: true];
        let _: () = msg_send![status_label, setLineBreakMode: 4isize]; // NSLineBreakByTruncatingTail
        let ascender: f64 = msg_send![status_font, ascender];
        let descender: f64 = msg_send![status_font, descender];
        let natural_h = ascender - descender + 1.0;
        let line_h = crate::theme::footer_line_height(natural_h, footer_h);
        // The footer text keeps the SAME reserve on both sides, so the settings gear can never
        // overlap it while its centre stays the panel's centre. The reserve includes the gear's own
        // width and gap -- reserving only the corner inset would let a long title draw under it.
        //
        // With the title off the only thing this label can still say is the empty-state hint, and
        // there is no band left to hold it: centre it in the card viewport instead.
        let (stat_x, stat_y, stat_w) = if footer_h > 0.0 {
            footer_text_frame(input, container_w, panel_h, line_h)
        } else {
            (0.0, ((panel_h - line_h) / 2.0).max(0.0), container_w)
        };
        let _: () = msg_send![status_label, setFrame: NSRect::new(
            NSPoint::new(stat_x, stat_y),
            NSSize::new(stat_w, line_h)
        )];
        // The gear is laid out HERE, with the text it must clear. Every path that re-centres the
        // footer (summon, card-close reflow, theme apply, corner-radius change) already calls this,
        // so the button can never be left at a stale frame while the text moves -- which is how a
        // shrunk panel would otherwise clip it.
        footer_settings::layout_and_repaint(input, NSSize::new(container_w, panel_h));
    }
}

/// Whether the switcher state considers the panel interactively visible. This is the semantic
/// session flag (rather than AppKit's transient `isVisible`, which stays true during order-out).
pub(crate) fn switcher_session_is_visible() -> bool {
    with_tab_state(|state_opt| state_opt.as_ref().is_some_and(|state| state.visible))
}

/// Whether a switcher summon is active, including the asynchronous first snapshot before the panel
/// reaches the screen. Demo open uses this rather than AppKit's transient visibility, which can
/// still be true for the delayed order-out of a session that has already semantically ended.
pub(crate) fn switcher_session_is_active() -> bool {
    with_tab_state(|state_opt| {
        state_opt
            .as_ref()
            .is_some_and(|state| state.visible || state.pending_first_show)
    })
}

/// Commit the currently selected switcher target. This is the explicit semantic command used by
/// demo playback rather than a simulation of modifier release: sticky state cannot veto it, but it
/// still shares the production commit path and therefore has the real focus-changing side effect.
pub(crate) fn commit_switcher_selection() -> bool {
    crate::debug_assert_main_thread();
    if !switcher_session_is_visible() {
        return false;
    }
    commit_selected_window(true);
    true
}

/// Cancel the current switcher session without committing its selection. Unlike `hide_overlay`,
/// which assumes the session state was already retired by the input path, this semantic entry clears
/// both a visible summon and a first summon whose window snapshot is still pending. Returns whether
/// there was a session to cancel.
pub(crate) fn cancel_switcher_session() -> bool {
    crate::debug_assert_main_thread();
    let had_session = with_tab_state(|state_opt| {
        let Some(state) = state_opt.as_mut() else {
            return false;
        };
        let had_session = state.visible || state.pending_first_show;
        state.visible = false;
        state.pending_first_show = false;
        state.pending_first_release = false;
        had_session
    });
    if had_session {
        hide_overlay();
    }
    had_session
}

pub(crate) fn hide_overlay() {
    // The session is over: end the sticky session and stop claiming chords, so the next summon
    // starts clean. The physical held record survives (see clear_sticky): a key the user is still
    // holding must keep its ownership until its release.
    clear_sticky();
    // Any in-flight gear press belongs to the summon that is ending; a later mouseUp must not act on
    // a session summoned in between.
    footer_settings::disarm();
    publish_panel_snapshot(false);
    // Any gesture claim over this session ends with it, and another session can be opened later.
    crate::mouse::gesture::session_state::set_switcher_visible(false);
    // The A2 layer asserts "the panel ended" by reading the snapshot, and this transition is what
    // it waits for; without a frame here the script keeps reading the previous visible=true.
    crate::e2e_state::record("panel-closed");
    stop_hover_timer();
    clear_thumbnail_scroll_drag();
    set_thumbnail_scroller_hover(false, false);
    // Drop the slot borrow before orderOut: AppKit can synchronously deliver resign-key here.
    let window = overlay_window_ptr();
    unsafe {
        if let Some(window) = window {
            let _: () = msg_send![window, orderOut: std::ptr::null::<AnyObject>()];
        }
    }
    crate::performance::end_switcher_activity();
    crate::thumbnail::wake_capture_worker();
    crate::thumbnail::log_capture_metrics("dismiss");
    // The settings window is never stashed/restored: the nonactivating panel never activates
    // the app, so the settings window stays at its natural z-order throughout the summon;
    // the switcher only collects it as a card and raises the target window.
}

/// Called when the switcher master switch is turned off: dismiss the overlay (orderOut)
/// and reset TAB_STATE.visible, so no stale state trips the next re-enable.
pub(crate) fn reset_switcher() {
    hide_overlay();
    with_tab_state(|state_opt| {
        if let Some(state) = state_opt.as_mut() {
            state.visible = false;
            state.pending_first_show = false;
            state.pending_first_release = false;
        }
    });
}

/// Debounce window before handling a display reconfiguration: let window
/// migration/scaling animations settle and coalesce notification bursts (one mode
/// switch may post several), then run a single full refresh.
const DISPLAY_RECONFIG_DELAY: f64 = 0.45;
/// Marks a debounced refresh as already scheduled; cleared when it fires, so
/// repeated notifications within the window coalesce into one pass.
static DISPLAY_RECONFIG_REFRESH_SCHEDULED: AtomicBool = AtomicBool::new(false);
/// Set when the next background window-snapshot apply should re-lay out the overlay
/// against the new display geometry (see handle_display_reconfiguration).
static DISPLAY_RECONFIG_RELAYOUT_PENDING: AtomicBool = AtomicBool::new(false);

/// Notification entry point (main thread): schedule one debounced full refresh
/// after a display reconfiguration.
pub(crate) fn schedule_display_reconfiguration_refresh() {
    if DISPLAY_RECONFIG_REFRESH_SCHEDULED.swap(true, Ordering::SeqCst) {
        log_debug!("[display] reconfiguration refresh already pending; notification coalesced");
        return;
    }
    unsafe {
        let Some(controller) = *crate::CONTROLLER.lock().unwrap() else {
            DISPLAY_RECONFIG_REFRESH_SCHEDULED.store(false, Ordering::SeqCst);
            return;
        };
        log_debug!(
            "[display] reconfiguration refresh scheduled in {:.2}s",
            DISPLAY_RECONFIG_DELAY
        );
        let _: () = msg_send![
            controller.0,
            performSelector: sel!(handleDisplayReconfiguration:),
            withObject: std::ptr::null::<AnyObject>(),
            afterDelay: DISPLAY_RECONFIG_DELAY
        ];
    }
}

/// Debounce timer fired (main thread): run the full post-reconfiguration refresh.
pub(crate) extern "C" fn on_display_reconfiguration(
    _self: *mut c_void,
    _cmd: Sel,
    _arg: *mut c_void,
) {
    callback_guard::void("on_display_reconfiguration", || {
        DISPLAY_RECONFIG_REFRESH_SCHEDULED.store(false, Ordering::SeqCst);
        handle_display_reconfiguration();
    });
}

/// Single refresh entry after a display reconfiguration (external/built-in
/// switch or resolution change):
/// 1. Kick a background window snapshot so TAB_STATE receives post-change
///    bounds (aspect and owning screen may change); when the overlay is
///    visible, mark the apply to re-layout so card widths follow the new
///    aspects.
/// 2. When visible, re-layout via show_overlay immediately: panel width/height
///    and centering are recomputed from live screen geometry (after an unplug
///    the panel could otherwise hover where the old screen was); the scroll
///    offset is clamped to the new range inside.
/// 3. Force a recapture of every known window thumbnail: cached frames carry
///    the old configuration's aspect and pixel height; deliveries swap cards
///    in place.
pub(crate) fn handle_display_reconfiguration() {
    let overlay_visible =
        with_tab_state(|state_opt| state_opt.as_ref().is_some_and(|state| state.visible));
    log_info!(
        "[overlay] display reconfiguration: overlay_visible={} screens={}",
        overlay_visible,
        unsafe {
            let screens: *mut AnyObject = msg_send![class!(NSScreen), screens];
            let count: usize = msg_send![screens, count];
            count
        }
    );
    // The snapshot request must run WITHOUT holding TAB_STATE (the refresh locks it again).
    request_window_refresh();
    if overlay_visible {
        // Refine bounds first: the snapshot apply consumes this flag and re-lays
        // out even when the window set itself is unchanged.
        DISPLAY_RECONFIG_RELAYOUT_PENDING.store(true, Ordering::SeqCst);
        // Re-layout against live screen geometry right away (bounds are stale but
        // panel size/position and capture pixel demand are already correct); the
        // post-snapshot second pass corrects card aspects.
        show_overlay();
    }
    let target_px_h = layout_snapshot().flow.capture_target_px_h;
    crate::thumbnail::refresh_for_display_change(target_px_h);
}

/// Consumed by the snapshot-apply path: after a display reconfiguration the overlay
/// must re-layout once even when the window set is unchanged.
pub(crate) fn take_display_relayout_pending() -> bool {
    DISPLAY_RECONFIG_RELAYOUT_PENDING.swap(false, Ordering::SeqCst)
}
#[cfg(test)]
mod card_plan_tests {
    use super::{CardLayout, CardPlan};
    use crate::theme::{self, ThemeInput};

    /// The plan is a definite value for a given card size: every frame is finite, non-empty and
    /// inside the card it describes. A geometry function whose result depends on something the
    /// caller did not pass in would show up here as a frame that moves between two calls.
    #[test]
    fn plan_card_produces_definite_frames_in_both_layouts() {
        let input = ThemeInput::current();
        for layout in [CardLayout::Thumbnail, CardLayout::IconOnly] {
            for (card_w, card_h) in [(300.0, 240.0), (420.0, 300.0), (180.0, 120.0)] {
                let plan = CardPlan::new(card_w, card_h, layout, &input);
                let again = CardPlan::new(card_w, card_h, layout, &input);
                assert_eq!(
                    plan, again,
                    "{layout:?} {card_w}x{card_h}: the plan is not a value"
                );

                let frames: Vec<(&str, crate::NSRect)> = match plan.thumbnail {
                    Some(thumb) => vec![
                        ("ring", plan.ring_frame),
                        ("close", plan.close_frame),
                        ("mini", thumb.mini_frame),
                        ("title", thumb.title_frame),
                        ("preview", thumb.preview_frame),
                    ],
                    None => vec![("ring", plan.ring_frame), ("close", plan.close_frame)],
                };
                for (name, frame) in frames {
                    assert!(
                        frame.origin.x.is_finite()
                            && frame.origin.y.is_finite()
                            && frame.size.width.is_finite()
                            && frame.size.height.is_finite(),
                        "{layout:?} {card_w}x{card_h}: the {name} frame is not finite: {frame:?}"
                    );
                    assert!(
                        frame.size.width > 0.0 && frame.size.height > 0.0,
                        "{layout:?} {card_w}x{card_h}: the {name} frame is empty: {frame:?}"
                    );
                }
                assert_eq!(plan.layout, layout);
            }
        }
    }

    /// The icon-only plan's vertical geometry is the theme's own: the card builder now lays the icon
    /// and the caption lines out from `theme::icon_card_layout`, so a plan that disagreed with it
    /// would draw the plate around one shape and the artwork around another.
    #[test]
    fn plan_card_agrees_with_the_themed_icon_layout() {
        let input = ThemeInput::current();
        let card_w = theme::card_w();
        let card_h = theme::card_h(&input);
        let plan = CardPlan::new(card_w, card_h, CardLayout::IconOnly, &input);
        let layout = theme::icon_card_layout(&input, card_w, card_h);

        assert_eq!(plan.icon_bottom, Some(layout.icon_bottom));
        // The plate is the theme's icon selection plate, un-nudged.
        let (px, py, pw, ph) = theme::icon_selection_plate(card_w, card_h);
        assert_eq!(plan.ring_frame.origin.x, px);
        assert_eq!(plan.ring_frame.origin.y, py);
        assert_eq!(plan.ring_frame.size.width, pw);
        assert_eq!(plan.ring_frame.size.height, ph);
        assert_eq!(plan.ring_radius, theme::icon_selection_plate_radius());
        // The icon-only card never lifts: its selection unit is the icon.
        assert_eq!(plan.selected_lift_of(true), 0.0);
        // The plate takes the same nudge the icon does, keeping the two concentric.
        let nudged = plan.ring_origin(true);
        assert_eq!(nudged.x, px);
        assert!(nudged.y > py);
        assert_eq!(plan.ring_origin(false), crate::NSPoint::new(px, py));
    }

    /// The thumbnail plan's caption row and preview are the theme's, and the caption text sits
    /// inside the row it belongs to. The two numbers the old refresh path re-derived
    /// (`caption_y + 2.0` and `close_sz = 24.0`) are now the plan's own and are asserted in terms
    /// of the row, not of a literal.
    #[test]
    fn plan_card_agrees_with_the_themed_thumbnail_metrics() {
        let input = ThemeInput::current();
        let card_w = 300.0;
        for card_h in [180.0, 220.0, 300.0, 420.0] {
            let plan = CardPlan::new(card_w, card_h, CardLayout::Thumbnail, &input);
            let thumb = plan.thumbnail.expect("a thumbnail card has a caption row");

            assert_eq!(
                thumb.caption_h,
                theme::thumb_caption_h_for_card(&input, card_h),
                "{card_h}: the caption row height must be the theme's"
            );
            assert_eq!(
                thumb.preview_h,
                theme::thumb_preview_h(&input, card_h),
                "{card_h}: the preview height must be the theme's"
            );
            assert!(
                (thumb.caption_y + thumb.caption_h + theme::THUMB_PAD - card_h).abs() < 1e-9,
                "{card_h}: the caption row must sit against the card's top padding"
            );
            assert!(
                (thumb.preview_frame.origin.y - theme::THUMB_PAD).abs() < 1e-9,
                "{card_h}: the preview must sit against the card's bottom padding"
            );
            // The title stays inside the caption row, and the close button does too: a title frame
            // that escaped its row is exactly what made the caption look misplaced.
            assert!(
                thumb.title_frame.origin.y >= thumb.caption_y - 1e-9
                    && thumb.title_frame.origin.y + thumb.title_frame.size.height
                        <= thumb.caption_y + thumb.caption_h + 1e-9,
                "{card_h}: the title frame {thumb:?} leaves its caption row"
            );
            assert!(
                thumb.title_frame.origin.x + thumb.title_frame.size.width
                    <= plan.close_frame.origin.x + 1e-9,
                "{card_h}: the title must truncate before the close button, or it draws under it"
            );
            assert!(
                plan.close_frame.origin.x + plan.close_frame.size.width
                    <= card_w - theme::THUMB_PAD + 1e-9,
                "{card_h}: the close button must stay inside the card's padding"
            );
            // The thumbnail card lifts as one unit while selected.
            assert!(plan.selected_lift_of(true) > 0.0);
            assert_eq!(plan.selected_lift_of(false), 0.0);
        }
    }
}
