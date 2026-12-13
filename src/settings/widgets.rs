//! Control builders: button/text-field/switch/slider/popup custom classes plus card and row layout builders.

use super::*;
use crate::callback_guard;
use objc2::runtime::Bool;

#[link(name = "AppKit", kind = "framework")]
extern "C" {
    pub(super) static NSFontAttributeName: *mut AnyObject;
    pub(super) static NSKernAttributeName: *mut AnyObject;
    pub(super) static NSForegroundColorAttributeName: *mut AnyObject;
}

/// The rendered width of `text` in the shared control font, in points.
///
/// Used to size a legend chip to its own label: a keycap is keyed to a *key*, and a name longer than
/// one glyph ("Page Down") has to widen its chip rather than being drawn one cell per character.
pub(super) unsafe fn measure_control_text_width(text: &str) -> f64 {
    let value = make_nsstring(text);
    let font: *mut AnyObject = msg_send![
        class!(NSFont),
        systemFontOfSize: crate::theme::FONT_CONTROL,
        weight: crate::theme::FONT_WEIGHT_REGULAR
    ];
    let attributes: *mut AnyObject = msg_send![
        class!(NSDictionary),
        dictionaryWithObject: font,
        forKey: NSFontAttributeName
    ];
    let size: NSSize = msg_send![value, sizeWithAttributes: attributes];
    CFRelease(value as *const c_void);
    if size.width.is_finite() && size.width > 0.0 {
        size.width
    } else {
        0.0
    }
}

/// Set a control's title and release the temporary NSString.
pub(super) unsafe fn set_control_title(obj: *mut AnyObject, title: &str) {
    let ns = make_nsstring(title);
    let _: () = msg_send![obj, setTitle: ns];
    CFRelease(ns as *const c_void);
}

pub(super) fn settings_palette() -> UiPalette {
    ui_palette()
}

/// 2pt inset accent focus ring (design-style §9/§10). CALayer draws its border inside the layer
/// bounds, which is the documented inset treatment; `focused == false` restores the idle border.
pub(super) unsafe fn apply_inset_focus_ring(
    view: *mut AnyObject,
    focused: bool,
    idle_border: u32,
    idle_width: f64,
) {
    if view.is_null() {
        return;
    }
    let layer: *mut AnyObject = msg_send![view, layer];
    if layer.is_null() {
        return;
    }
    if focused {
        crate::ffi::layer_set_border(
            layer,
            crate::ffi::hex_to_cg_color(settings_palette().accent),
        );
        let _: () = msg_send![layer, setBorderWidth: 2.0f64];
    } else {
        if idle_width > 0.0 {
            crate::ffi::layer_set_border(layer, crate::ffi::hex_to_cg_color(idle_border));
        }
        let _: () = msg_send![layer, setBorderWidth: idle_width];
    }
}

/// Why a button wears the accent ring: keyboard focus, or a recorder that is listening.
///
/// Both states write the SAME layer border, so they cannot be tracked separately: a recorder that is
/// focused and then starts a capture must keep the ring after focus moves elsewhere, and a capture
/// that ends while the button still has focus must keep the focus ring. One merged state per button
/// is what makes either order come out right.
#[derive(Clone, Copy, Default)]
struct RingState {
    focused: bool,
    listening: bool,
}

impl RingState {
    /// Whether the accent ring is due.
    fn wants_accent(self) -> bool {
        self.focused || self.listening
    }
}

/// The ring states that exist right now, keyed by the button's address.
///
/// Address-keyed like every other settings registry: `clear_settings_ring_states` empties it when the
/// content hierarchy is replaced, before those views are released.
static RING_STATES: std::sync::LazyLock<
    std::sync::Mutex<std::collections::HashMap<usize, RingState>>,
> = std::sync::LazyLock::new(|| std::sync::Mutex::new(std::collections::HashMap::new()));

/// Update one flag of a button's ring state, dropping the entry when neither state applies.
fn update_ring_state(button: *mut AnyObject, update: impl FnOnce(&mut RingState)) {
    if button.is_null() {
        return;
    }
    let Ok(mut states) = RING_STATES.lock() else {
        return;
    };
    let key = button as usize;
    let state = states.entry(key).or_default();
    update(state);
    if !state.wants_accent() {
        states.remove(&key);
    }
}

/// Paint the ring from the merged state: accent while focused or listening, else the resting border.
unsafe fn apply_ring_state(button: *mut AnyObject) {
    if button.is_null() {
        return;
    }
    let state = RING_STATES
        .lock()
        .ok()
        .and_then(|states| states.get(&(button as usize)).copied())
        .unwrap_or_default();
    apply_inset_focus_ring(
        button,
        state.wants_accent(),
        settings_palette().card_border,
        1.0,
    );
}

/// Mark a recorder button as LISTENING for its input, or clear the mark.
///
/// The accent ring is the design's contract for a control in an active state, so the recorder wears
/// it while it waits for a chord or a mouse button: the button itself says it is live. Its text
/// cannot carry that (a prompt inside the 110pt value box is truncated), and the row's caption
/// already says what to press. Clearing the mark leaves only the focus ring, if the button still has
/// it.
pub(super) unsafe fn set_recorder_listening(button: *mut AnyObject, listening: bool) {
    update_ring_state(button, |state| state.listening = listening);
    apply_ring_state(button);
}

/// Drop every ring state before the settings views they name are released.
pub(super) fn clear_settings_ring_states() {
    if let Ok(mut states) = RING_STATES.lock() {
        states.clear();
    }
}

/// Shared NSTextField delegate: shows the inset accent ring while the field is being edited.
extern "C" fn settings_text_field_focus_did_begin(
    _self: *mut AnyObject,
    _cmd: Sel,
    notification: *mut AnyObject,
) {
    callback_guard::void("settings_text_field_focus_did_begin", || unsafe {
        let field: *mut AnyObject = msg_send![notification, object];
        apply_inset_focus_ring(field, true, 0, 0.0);
    });
}

extern "C" fn settings_text_field_focus_did_end(
    _self: *mut AnyObject,
    _cmd: Sel,
    notification: *mut AnyObject,
) {
    callback_guard::void("settings_text_field_focus_did_end", || unsafe {
        let field: *mut AnyObject = msg_send![notification, object];
        apply_inset_focus_ring(field, false, 0, 0.0);
    });
}

fn settings_text_field_delegate() -> *mut AnyObject {
    static CLASS: OnceLock<StaticClass> = OnceLock::new();
    static DELEGATE: OnceLock<usize> = OnceLock::new();
    let cls = StaticClass::register_once(&CLASS, c"OhMyTabSettingsTextFieldDelegate", || {
        build_class(
            c"OhMyTabSettingsTextFieldDelegate",
            class!(NSObject),
            |builder| unsafe {
                builder.add_method::<AnyObject, _>(
                    sel!(controlTextDidBeginEditing:),
                    settings_text_field_focus_did_begin
                        as unsafe extern "C" fn(*mut AnyObject, Sel, *mut AnyObject),
                );
                builder.add_method::<AnyObject, _>(
                    sel!(controlTextDidEndEditing:),
                    settings_text_field_focus_did_end
                        as unsafe extern "C" fn(*mut AnyObject, Sel, *mut AnyObject),
                );
            },
        )
    });
    *DELEGATE.get_or_init(|| unsafe {
        let delegate: *mut AnyObject = msg_send![cls.0 as *mut AnyObject, new];
        delegate as usize
    }) as *mut AnyObject
}

/// Return a flipped NSView class for embedded flows that use top-down child coordinates.
pub(crate) fn flipped_settings_view_class() -> *mut AnyObject {
    static CLASS: OnceLock<StaticClass> = OnceLock::new();
    StaticClass::register_once(&CLASS, c"OhMyTabFlippedSettingsView", || {
        build_class(
            c"OhMyTabFlippedSettingsView",
            class!(NSView),
            |builder| unsafe {
                builder.add_method::<AnyObject, _>(
                    sel!(isFlipped),
                    flipped_settings_view_is_flipped
                        as unsafe extern "C" fn(*mut AnyObject, Sel) -> Bool,
                );
            },
        )
    })
    .0 as *mut AnyObject
}

extern "C" fn flipped_settings_view_is_flipped(_this: *mut AnyObject, _cmd: Sel) -> Bool {
    callback_guard::value("flipped_settings_view_is_flipped", Bool::YES, || Bool::YES)
}

/// Semantic text roles used by every settings label and control.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum SettingsTextRole {
    Primary,
    Secondary,
    Sidebar,
    Muted,
    /// A settings row's description line (the mock's `.setting-desc`, `--text-3`). Distinct from
    /// `Muted`, which is the shared subtitle/version-string ink.
    SettingDesc,
    Disabled,
    /// The selected sidebar item's ink on its flat nav tint (`nav_active_bg`); the mock's
    /// `--nav-active-ink`, which replaces the accent-as-text role that used to sit there.
    NavActive,
    /// Link-colored body text: external links. Text, so it carries the 4.5:1 text floor that
    /// `Accent` (3.40:1 on the light window) cannot.
    Link,
    /// Hover state of `Link`, related to it as the palette's `accent_hover` is to `accent`.
    LinkHover,
    Destructive,
    /// Status text in a state the user wants (`success_text`): permission granted, an extension
    /// elected. Semantic, so it never labels a category (see `docs/design-style-en.md` §3.1).
    Success,
}

/// Resolve one text role from the active light/dark palette.
pub(super) fn settings_text_color(role: SettingsTextRole) -> *mut AnyObject {
    let palette = settings_palette();
    let color = match role {
        SettingsTextRole::Primary => palette.primary_text,
        SettingsTextRole::Secondary => palette.secondary_text,
        SettingsTextRole::Sidebar => palette.sidebar_text,
        SettingsTextRole::Muted => palette.muted_text,
        SettingsTextRole::SettingDesc => palette.setting_desc_text,
        SettingsTextRole::Disabled => palette.disabled_text,
        SettingsTextRole::NavActive => palette.nav_active_ink,
        SettingsTextRole::Link => palette.link_text,
        SettingsTextRole::LinkHover => palette.link_text_hover,
        SettingsTextRole::Destructive => palette.destructive,
        SettingsTextRole::Success => palette.success_text,
    };
    crate::ffi::hex_to_ns_color(color)
}

/// Apply a semantic text role to a text-bearing AppKit view.
pub(super) unsafe fn apply_settings_text_role(view: *mut AnyObject, role: SettingsTextRole) {
    if view.is_null() {
        return;
    }
    let color = settings_text_color(role);
    if msg_send![view, respondsToSelector: sel!(setTextColor:)] {
        let _: () = msg_send![view, setTextColor: color];
    } else if msg_send![view, respondsToSelector: sel!(setContentTintColor:)] {
        let _: () = msg_send![view, setContentTintColor: color];
    }
}

/// Map legacy HTML reference colors to the corresponding role in the active palette. Keeping
/// this compatibility layer lets the many settings controls share one dark/light implementation
/// without changing their layout-specific call sites.
pub(super) fn themed_settings_color(hex: u32) -> u32 {
    let p = settings_palette();
    if !p.dark {
        return hex;
    }
    match hex {
        0xFFFFFFAD => p.button_bg,
        0x7676801F | 0x7676801E => p.field_bg,
        0xFFFFFFC7 => p.footer_button_bg,
        0x76768024 | 0x7676802B => p.hover_bg,
        0x0A84FFFF => p.accent,
        0x0077EDFF => p.accent_hover,
        0xFF3B30FF => p.destructive,
        0xD70015FF => p.destructive_hover,
        0xFFFFFFFF => p.accent_text,
        0x2E2E2EFF | 0x2C2C30FF | 0x44444AFF => p.button_text,
        _ => hex,
    }
}

/// Apply the HTML button surface to native NSButton instances.
pub(super) unsafe fn style_html_button(button: *mut AnyObject, background_hex: u32, text_hex: u32) {
    let _: () = msg_send![button, setBezelStyle: 0isize];
    let _: () = msg_send![button, setBordered: false];
    let _: () = msg_send![button, setWantsLayer: true];
    let layer: *mut AnyObject = msg_send![button, layer];
    if !layer.is_null() {
        let palette = settings_palette();
        layer_set_background(
            layer,
            crate::ffi::hex_to_cg_color(themed_settings_color(background_hex)),
        );
        crate::ffi::layer_set_border(layer, crate::ffi::hex_to_cg_color(palette.card_border));
        let _: () = msg_send![layer, setBorderWidth: 1.0f64];
        let _: () = msg_send![layer, setCornerRadius: crate::theme::RADIUS_CONTROL];
        let _: () = msg_send![layer, setMasksToBounds: true];
    }
    let text_color = crate::ffi::hex_to_ns_color(themed_settings_color(text_hex));
    let _: () = msg_send![button, setContentTintColor: text_color];
}

/// The class handle, so a super dispatch can name the class that defined the override.
pub(super) fn html_action_button_class_handle() -> StaticClass {
    static CLASS: OnceLock<StaticClass> = OnceLock::new();
    StaticClass::register_once(&CLASS, c"OhMyTabHtmlActionButton", || {
        build_class(
            c"OhMyTabHtmlActionButton",
            class!(NSButton),
            |builder| unsafe {
                builder.add_method::<AnyObject, _>(
                    sel!(mouseEntered:),
                    html_action_button_mouse_entered
                        as unsafe extern "C" fn(*mut AnyObject, Sel, *mut AnyObject),
                );
                builder.add_method::<AnyObject, _>(
                    sel!(mouseExited:),
                    html_action_button_mouse_exited
                        as unsafe extern "C" fn(*mut AnyObject, Sel, *mut AnyObject),
                );
                // become/resignFirstResponder return BOOL, not void.
                builder.add_method::<AnyObject, _>(
                    sel!(becomeFirstResponder),
                    html_action_button_become_first_responder
                        as unsafe extern "C" fn(*mut AnyObject, Sel) -> Bool,
                );
                builder.add_method::<AnyObject, _>(
                    sel!(resignFirstResponder),
                    html_action_button_resign_first_responder
                        as unsafe extern "C" fn(*mut AnyObject, Sel) -> Bool,
                );
                builder.add_method::<AnyObject, _>(
                    sel!(updateTrackingAreas),
                    html_action_button_update_tracking_areas
                        as unsafe extern "C" fn(*mut AnyObject, Sel),
                );
            },
        )
    })
}

pub(super) fn html_action_button_class() -> *mut AnyObject {
    html_action_button_class_handle().0 as *mut AnyObject
}

/// Resolve the fill a `SettingsButton` shows while hovered, from the palette-selecting `tag`.
///
/// `tag` carries the role's palette slot, not an action id (see `SettingsButtonRole::style`).
/// Roles with a dedicated hover token use it; the rest use the generic `hover_bg` tint, which
/// layers over whatever surface the role's normal color already provides.
pub(super) fn action_button_hover_color(tag: isize, palette: crate::theme::UiPalette) -> u32 {
    match tag {
        -2 => palette.accent_hover,
        -4 => palette.destructive_hover,
        // Field-family buttons deepen the same wash on hover (`.btn:hover`/`--field-hover`).
        -3 | -6 => palette.field_hover,
        // The footer action deepens its own surface; `hover_bg` is the row wash, and painting it
        // over an opaque button read as a different material rather than "this row is live".
        -1 => palette.footer_button_hover,
        // The transparent role: a full-row hit target whose owner draws the only visual state (the
        // selection wash). Painting it on hover would add a second highlight the design does not have.
        -5 => 0x0000_0000,
        _ => palette.hover_bg,
    }
}

/// Resolve the fill a `SettingsButton` returns to when the pointer leaves.
///
/// This must reproduce the role's own normal color exactly; `SettingsButtonRole::style` is the
/// authority for that mapping, and the test below pins the two together so a new role cannot
/// leave a button stuck on its hover fill.
pub(super) fn action_button_normal_color(tag: isize, palette: crate::theme::UiPalette) -> u32 {
    match tag {
        -2 => palette.accent,
        -1 => palette.footer_button_bg,
        -3 | -6 => palette.field_bg,
        -4 => palette.destructive,
        // The transparent role's normal state is no fill at all (see `action_button_hover_color`).
        -5 => 0x0000_0000,
        // Every remaining role uses a negative slot; `button_bg` is the neutral fallback.
        _ => palette.button_bg,
    }
}

pub(super) extern "C" fn html_action_button_mouse_entered(
    this: *mut AnyObject,
    _cmd: Sel,
    _event: *mut AnyObject,
) {
    callback_guard::void("html_action_button_mouse_entered", || unsafe {
        let button = this;
        let tag: isize = msg_send![button, tag];
        let hover = action_button_hover_color(tag, settings_palette());
        let layer: *mut AnyObject = msg_send![button, layer];
        if !layer.is_null() {
            layer_set_background(
                layer,
                crate::ffi::hex_to_cg_color(themed_settings_color(hover)),
            );
        }
    });
}

/// Remove only the tracking areas this module attached to `view`, leaving every foreign area alone.
///
/// A geometry change (a page scroll calls `updateTrackingAreas`) rebuilds the hover zone from the
/// live bounds. Removing *every* area also removed the disabled-hint zone `SettingsTooltip` owns and
/// keeps in an address-keyed registry: the view released that zone, the registry kept its address,
/// and the next mapping-row rebuild messaged freed memory (2026-12-11 EXC_BAD_ACCESS). The owner is
/// the object the area was created with, so only our hover zone names the button itself.
unsafe fn remove_own_tracking_areas(view: *mut AnyObject) {
    if view.is_null() {
        return;
    }
    let areas: *mut AnyObject = msg_send![view, trackingAreas];
    if areas.is_null() {
        return;
    }
    let count: usize = msg_send![areas, count];
    // Backwards, like the pre-fix loop: removal mutates the view, and the array is a snapshot.
    for index in (0..count).rev() {
        let area: *mut AnyObject = msg_send![areas, objectAtIndex: index as isize];
        if area.is_null() {
            continue;
        }
        let owner: *mut AnyObject = msg_send![area, owner];
        if owner == view {
            let _: () = msg_send![view, removeTrackingArea: area];
        }
    }
}

/// Rebuild the button's tracking area from its CURRENT bounds.
///
/// The tracking area used to be installed once, at construction, over the frame the button was
/// created with. Anything that moves or resizes the button afterwards -- `render_row` sets its frame
/// again when it places the action button, and a rebuild reuses a different geometry -- leaves that
/// area describing where the button USED to be: the pointer then enters the real button with no
/// `mouseEntered:`, or leaves it with no `mouseExited:`, and the hover fill sticks. AppKit asks a
/// view to re-establish its areas exactly when its geometry changes, so the area is built there and
/// nowhere else.
pub(super) extern "C" fn html_action_button_update_tracking_areas(this: *mut AnyObject, _cmd: Sel) {
    callback_guard::void("html_action_button_update_tracking_areas", || unsafe {
        let button = this;
        remove_own_tracking_areas(button);
        let bounds: NSRect = msg_send![button, bounds];
        let tracking: *mut AnyObject = msg_send![class!(NSTrackingArea), alloc];
        let tracking: *mut AnyObject = msg_send![
            tracking,
            initWithRect: bounds,
            options: 0x01u64 | 0x80u64 | 0x200u64, // mouseEnteredAndExited | activeAlways | inVisibleRect
            owner: button,
            userInfo: std::ptr::null::<AnyObject>()
        ];
        if !tracking.is_null() {
            let _: () = msg_send![button, addTrackingArea: tracking];
            release_obj(tracking);
        }
    });
}

pub(super) extern "C" fn html_action_button_mouse_exited(
    this: *mut AnyObject,
    _cmd: Sel,
    _event: *mut AnyObject,
) {
    callback_guard::void("html_action_button_mouse_exited", || unsafe {
        let button = this;
        let tag: isize = msg_send![button, tag];
        let normal = action_button_normal_color(tag, settings_palette());
        let layer: *mut AnyObject = msg_send![button, layer];
        if !layer.is_null() {
            layer_set_background(
                layer,
                crate::ffi::hex_to_cg_color(themed_settings_color(normal)),
            );
        }
    });
}

extern "C" fn html_action_button_become_first_responder(this: *mut AnyObject, _cmd: Sel) -> Bool {
    callback_guard::value(
        "html_action_button_become_first_responder",
        Bool::NO,
        || {
            unsafe {
                type F = unsafe extern "C" fn(*mut ObjcSuper, Sel) -> Bool;
                let mut sup = ObjcSuper::for_defined_class(
                    this as *mut c_void,
                    html_action_button_class_handle(),
                );
                let send: F = std::mem::transmute(objc_msgSendSuper as *const ());
                let accepted = send(&mut sup, sel!(becomeFirstResponder));
                if accepted.as_bool() {
                    // Idle border is the 1pt card_border; focus swaps it for the 2pt accent ring,
                    // and a recorder that is also listening keeps it for whichever reason holds.
                    update_ring_state(this, |state| state.focused = true);
                    apply_ring_state(this);
                }
                accepted
            }
        },
    )
}

extern "C" fn html_action_button_resign_first_responder(this: *mut AnyObject, _cmd: Sel) -> Bool {
    callback_guard::value(
        "html_action_button_resign_first_responder",
        Bool::NO,
        || unsafe {
            type F = unsafe extern "C" fn(*mut ObjcSuper, Sel) -> Bool;
            let mut sup = ObjcSuper::for_defined_class(
                this as *mut c_void,
                html_action_button_class_handle(),
            );
            let send: F = std::mem::transmute(objc_msgSendSuper as *const ());
            let accepted = send(&mut sup, sel!(resignFirstResponder));
            if accepted.as_bool() {
                // Focus is gone, but a recorder that is still listening keeps the ring.
                update_ring_state(this, |state| state.focused = false);
                apply_ring_state(this);
            }
            accepted
        },
    )
}

/// Create a settings action button with a semantic normal/hover style. All buttons use the same
/// tracking area and dynamic AppKit subclass; the tag only selects the hover palette and remains
/// compatible with existing positive tags used by mapping rows.
#[allow(clippy::too_many_arguments)]
pub(super) unsafe fn make_settings_styled_button(
    frame: NSRect,
    title: &str,
    target: *mut AnyObject,
    action: Sel,
    background_hex: u32,
    text_hex: u32,
    hover_tag: isize,
) -> *mut AnyObject {
    let button: *mut AnyObject = msg_send![html_action_button_class(), alloc];
    let button: *mut AnyObject = msg_send![button, initWithFrame: frame];
    set_control_title(button, title);
    let _: () = msg_send![button, setControlSize: 0isize]; // NSControlSizeRegular
    let font: *mut AnyObject =
        msg_send![class!(NSFont), systemFontOfSize: crate::theme::FONT_CONTROL];
    let _: () = msg_send![button, setFont: font];
    // HTML .small-btn / footer buttons: translucent white surface with a hairline border.
    style_html_button(button, background_hex, text_hex);
    let _: () = msg_send![button, setTag: hover_tag];
    // No tracking area here: `updateTrackingAreas` installs it from the button's live bounds, which
    // is the only geometry that stays correct once the renderer places the button (see there).
    let _: () = msg_send![button, setTarget: target];
    let _: () = msg_send![button, setAction: action];
    button
}

/// Configure a settings button to show wrapped text, returning the height needed for at most
/// `max_lines` lines. The native cell keeps the button interaction/bezel, while a disabled child
/// label owns multiline drawing so AppKit cannot collapse the title back to one line.
pub(crate) unsafe fn configure_settings_button_wrapping(
    button: *mut AnyObject,
    width: f64,
    max_lines: usize,
) -> f64 {
    if button.is_null() {
        return 30.0;
    }
    let title: *mut AnyObject = msg_send![button, title];
    let title_utf8: *const std::ffi::c_char = msg_send![title, UTF8String];
    let title = if title_utf8.is_null() {
        String::new()
    } else {
        std::ffi::CStr::from_ptr(title_utf8)
            .to_string_lossy()
            .into_owned()
    };
    let label_w = (width - 16.0).max(1.0);
    let label: *mut AnyObject = msg_send![class!(NSTextField), alloc];
    let label: *mut AnyObject = msg_send![
        label,
        initWithFrame: NSRect::new(NSPoint::new(8.0, 0.0), NSSize::new(label_w, 36.0))
    ];
    let _: () = msg_send![label, setBezeled: false];
    let _: () = msg_send![label, setDrawsBackground: false];
    let _: () = msg_send![label, setEditable: false];
    let _: () = msg_send![label, setSelectable: false];
    let _: () = msg_send![label, setEnabled: false];
    let _: () = msg_send![label, setAlignment: 1isize]; // NSTextAlignmentCenter
    let _: () = msg_send![label, setUsesSingleLineMode: false];
    let _: () = msg_send![label, setLineBreakMode: 0isize]; // NSLineBreakByWordWrapping
    if msg_send![label, respondsToSelector: sel!(setMaximumNumberOfLines:)] {
        let _: () = msg_send![label, setMaximumNumberOfLines: max_lines.max(1) as isize];
    }
    if msg_send![label, respondsToSelector: sel!(setTruncatesLastVisibleLine:)] {
        let _: () = msg_send![label, setTruncatesLastVisibleLine: true];
    }
    let _: () = msg_send![label, setPreferredMaxLayoutWidth: label_w];
    let title_ns = make_nsstring(&title);
    let _: () = msg_send![label, setStringValue: title_ns];
    CFRelease(title_ns as *const c_void);

    let button_cell: *mut AnyObject = msg_send![button, cell];
    if !button_cell.is_null() && msg_send![button_cell, respondsToSelector: sel!(font)] {
        let font: *mut AnyObject = msg_send![button_cell, font];
        if !font.is_null() {
            let _: () = msg_send![label, setFont: font];
        }
    }
    let tint: *mut AnyObject = msg_send![button, contentTintColor];
    if !tint.is_null() {
        let _: () = msg_send![label, setTextColor: tint];
    }
    crate::ffi::set_text_field_line_height(
        label,
        crate::theme::line_height(
            crate::theme::FONT_CONTROL,
            crate::theme::LINE_HEIGHT_BODY_RATIO,
        ),
    );
    let label_cell: *mut AnyObject = msg_send![label, cell];
    if !label_cell.is_null()
        && msg_send![label_cell, respondsToSelector: sel!(setVerticalAlignment:)]
    {
        let _: () = msg_send![label_cell, setVerticalAlignment: 1isize];
    }
    let _: () = msg_send![button, addSubview: label];
    release_obj(label);
    let empty_title = make_nsstring("");
    let _: () = msg_send![button, setTitle: empty_title];
    CFRelease(empty_title as *const c_void);

    if msg_send![label, respondsToSelector: sel!(setMaximumNumberOfLines:)] {
        let _: () = msg_send![label, setMaximumNumberOfLines: 1isize];
    }
    let single_line: NSSize = msg_send![label, sizeThatFits: NSSize::new(label_w, 10_000.0)];
    if msg_send![label, respondsToSelector: sel!(setMaximumNumberOfLines:)] {
        let _: () = msg_send![label, setMaximumNumberOfLines: max_lines.max(1) as isize];
    }
    let measured: NSSize = msg_send![label, sizeThatFits: NSSize::new(label_w, 10_000.0)];
    let line_height = if single_line.height.is_finite() && single_line.height > 0.0 {
        single_line.height
    } else {
        17.0
    };
    let max_lines = max_lines.max(1) as f64;
    let max_height = (line_height * max_lines + 8.0).ceil();
    let measured_height = if measured.height.is_finite() && measured.height > 0.0 {
        (measured.height + 8.0).ceil()
    } else {
        30.0
    };
    let required_height = measured_height.clamp(30.0, max_height.max(30.0));
    center_settings_button_label_for_width(button, width, required_height);
    required_height
}

/// Center the shared multiline label inside the button's final frame.
pub(crate) unsafe fn center_settings_button_label(button: *mut AnyObject, height: f64) {
    if button.is_null() {
        return;
    }
    let bounds: NSRect = msg_send![button, bounds];
    center_settings_button_label_for_width(button, bounds.size.width, height);
}

unsafe fn center_settings_button_label_for_width(button: *mut AnyObject, width: f64, height: f64) {
    if button.is_null() {
        return;
    }
    let subviews: *mut AnyObject = msg_send![button, subviews];
    if subviews.is_null() {
        return;
    }
    let count: usize = msg_send![subviews, count];
    let label = (0..count).find_map(|index| {
        let child: *mut AnyObject = msg_send![subviews, objectAtIndex: index as isize];
        if msg_send![child, isKindOfClass: class!(NSTextField)] {
            Some(child)
        } else {
            None
        }
    });
    let Some(label) = label else { return };

    let label_w = (width - 16.0).max(1.0);
    let measured: NSSize = msg_send![label, sizeThatFits: NSSize::new(label_w, 10_000.0)];
    let mut text_h = if measured.height.is_finite() && measured.height > 0.0 {
        measured.height.min(height.max(1.0))
    } else {
        height.max(1.0)
    };
    // A frame shorter than the field's forced line box cannot hold the line: the glyphs draw at
    // the forced height regardless and spill below the centred band. Grow the frame to at least
    // the forced height (still capped by the button) before centring.
    let forced = crate::ffi::text_field_forced_line_height(label);
    if forced > text_h {
        text_h = forced.min(height.max(1.0));
    }
    // The forced line box drops the glyphs below the frame's centre by its extra leading; shift
    // the centred origin by that amount so the ink lands on the button's centre (as `center_label`
    // does for row labels). The helper signs it for the superview's axis -- the button is flipped
    // -- and an unforced label reports 0, keeping the plain centred origin.
    let origin_y =
        (height - text_h).max(0.0) / 2.0 + crate::ffi::text_field_line_height_correction(label);
    let label_frame = NSRect::new(NSPoint::new(8.0, origin_y), NSSize::new(label_w, text_h));
    let _: () = msg_send![label, setFrame: label_frame];
}

/// Rebuild the styled button's tracking area after its frame changes.
pub(crate) unsafe fn refresh_settings_button_tracking(button: *mut AnyObject) {
    if button.is_null() {
        return;
    }
    remove_own_tracking_areas(button);
    let bounds: NSRect = msg_send![button, bounds];
    let tracking: *mut AnyObject = msg_send![class!(NSTrackingArea), alloc];
    let tracking: *mut AnyObject = msg_send![
        tracking,
        initWithRect: bounds,
        options: 0x01u64 | 0x80u64 | 0x200u64,
        owner: button,
        userInfo: std::ptr::null::<AnyObject>()
    ];
    let _: () = msg_send![button, addTrackingArea: tracking];
    release_obj(tracking);
}

/// How many times the sidebar label's ink has been measured since the process started.
///
/// The measurement renders a bitmap and scans it, which blocks the main thread long enough to be felt,
/// so it must not sit on a colour-only path. This counter exists for `--smoke-settings-layout` to
/// assert that: hover and a page switch change colour but cannot move geometry, so the count must not
/// move either. Without a counter the regression is invisible -- re-measuring computes the same frame,
/// so comparing frames before and after would report "unchanged" on the slow implementation too.
pub(super) static SIDEBAR_INK_MEASUREMENTS: AtomicUsize = AtomicUsize::new(0);

/// How many ink measurements have run so far, for `--smoke-settings-layout` to assert that a
/// colour-only path (hover, page switch) did not run one.
pub(super) fn sidebar_ink_measurement_count() -> usize {
    SIDEBAR_INK_MEASUREMENTS.load(Ordering::SeqCst)
}

pub(super) static SIDEBAR_SELECTED: AtomicUsize = AtomicUsize::new(0);
pub(super) static SIDEBAR_HOVERED: AtomicUsize = AtomicUsize::new(0);
pub(super) static SIDEBAR_TITLE_LABELS: LazyLock<MainThreadSlot<HashMap<usize, ObjPtr>>> =
    LazyLock::new(|| unsafe { MainThreadSlot::new(HashMap::new()) });
pub(super) static SIDEBAR_ICON_VIEWS: LazyLock<MainThreadSlot<HashMap<usize, ObjPtr>>> =
    LazyLock::new(|| unsafe { MainThreadSlot::new(HashMap::new()) });

/// A sidebar label's resolved geometry, with the inputs that determine it.
///
/// `center_sidebar_label` is reached from colour-only paths -- switching pages re-applies every title
/// even though only the accent colour moved -- and resolving the frame costs a bitmap render and scan
/// on the main thread. Reusing the resolved frame whenever these inputs are unchanged keeps those
/// paths off the measurement while still re-applying the frame, so a caller that changed the colour
/// gets the geometry it already had rather than a stale one.
/// The inputs that determine a sidebar label's resolved frame. Equality means "the frame is still
/// valid", so this carries every input the resolution depends on and *only* those: a result field here
/// would make an unchanged label look changed and the cache would never hit.
#[derive(Clone, PartialEq, Debug)]
struct SidebarLabelGeometry {
    row_h: f64,
    width: f64,
    title: String,
    font_size: f64,
    /// The backing scale the ink was measured at. The measurement reads a bitmap, so its result is
    /// quantised to the backing store's pixels: the same logical geometry can resolve differently on
    /// a 1x and a 2x display, and a window moved between them must not reuse the other's answer.
    /// `0.0` means the label had no window yet (see `center_sidebar_label`).
    backing_scale: f64,
}

/// A resolved frame together with the inputs it was resolved from.
#[derive(Clone, Debug)]
struct ResolvedSidebarLabel {
    key: SidebarLabelGeometry,
    origin_y: f64,
    height: f64,
}

static SIDEBAR_LABEL_GEOMETRY: LazyLock<MainThreadSlot<HashMap<usize, ResolvedSidebarLabel>>> =
    LazyLock::new(|| unsafe { MainThreadSlot::new(HashMap::new()) });
pub(super) static SIDEBAR_UPDATE_DOTS: LazyLock<MainThreadSlot<HashMap<usize, ObjPtr>>> =
    LazyLock::new(|| unsafe { MainThreadSlot::new(HashMap::new()) });

/// Forget the hovered row WITHOUT messaging it.
///
/// `clear_sidebar_hover` deliberately resets the fill on the stored button, which is only sound
/// while that view is alive. Here the view is being replaced, so that message is the very thing we
/// must not send; dropping the address is the only safe action, and the old view is destroyed
/// moments later with nothing left painted.
///
/// `SIDEBAR_HOVERED` is read back out as a raw pointer by `apply_sidebar_hover` (to un-hover the
/// previously hovered row) and by `clear_sidebar_hover`, so leaving a freed address in it turns the
/// next sidebar mouse-enter or mouse-exit into a message to a deallocated object.
pub(super) fn forget_sidebar_hover() {
    SIDEBAR_HOVERED.store(0, Ordering::SeqCst);
}

/// Drop every sidebar registry that caches a raw view address, plus the hovered-row pointer.
///
/// Call this before (re)building the sidebar and before the content hierarchy is released. The maps
/// hold `usize` addresses of the label, icon and dot views with no retain of their own, so once a
/// rebuild releases those views the keys are dangling; the next hover hit-test would message freed
/// memory. `SIDEBAR_TITLE_LABELS` is additionally *iterated as the list of sidebar buttons* by
/// `sidebar_button_under_pointer`, so a stale key there is dereferenced directly.
pub(super) fn clear_sidebar_view_registries() {
    forget_sidebar_hover();
    SIDEBAR_TITLE_LABELS.lock().unwrap().clear();
    SIDEBAR_ICON_VIEWS.lock().unwrap().clear();
    SIDEBAR_UPDATE_DOTS.lock().unwrap().clear();
    // Same rule as the maps above: this one is keyed by the label's address, and a rebuild releases
    // those labels. A new label landing on a recycled address would otherwise inherit the previous
    // one's geometry and draw at the wrong height without ever measuring.
    SIDEBAR_LABEL_GEOMETRY.lock().unwrap().clear();
}

pub(super) extern "C" fn external_link_mouse_entered(
    this: *mut AnyObject,
    _cmd: Sel,
    _event: *mut AnyObject,
) {
    callback_guard::void("external_link_mouse_entered", || unsafe {
        let color = settings_text_color(SettingsTextRole::LinkHover);
        let _: () = msg_send![this, setTextColor: color];
        let cursor: *mut AnyObject = msg_send![class!(NSCursor), pointingHandCursor];
        let _: () = msg_send![cursor, set];
    });
}

pub(super) extern "C" fn external_link_mouse_exited(
    this: *mut AnyObject,
    _cmd: Sel,
    _event: *mut AnyObject,
) {
    callback_guard::void("external_link_mouse_exited", || unsafe {
        let color = settings_text_color(SettingsTextRole::Link);
        let _: () = msg_send![this, setTextColor: color];
        let cursor: *mut AnyObject = msg_send![class!(NSCursor), arrowCursor];
        let _: () = msg_send![cursor, set];
    });
}

pub(super) extern "C" fn external_link_mouse_down(
    this: *mut AnyObject,
    _cmd: Sel,
    _event: *mut AnyObject,
) {
    callback_guard::void("external_link_mouse_down", || unsafe {
        let tag: isize = msg_send![this, tag];
        if tag == 1 {
            handle_open_github(
                std::ptr::null_mut(),
                sel!(handleOpenGithub:),
                std::ptr::null_mut(),
            );
        } else {
            handle_open_official_website(
                std::ptr::null_mut(),
                sel!(handleOpenOfficialWebsite:),
                std::ptr::null_mut(),
            );
        }
    });
}

pub(super) static SIDEBAR_HOVER_TRACKER: MainThreadSlot<Option<ObjPtr>> =
    unsafe { MainThreadSlot::new(None) };

/// Clear the active row fill when the settings window hides or changes pages.
pub(super) unsafe fn clear_sidebar_hover() {
    let hovered = SIDEBAR_HOVERED.swap(0, Ordering::SeqCst) as *mut AnyObject;
    if !hovered.is_null() {
        set_sidebar_hovered(hovered, false);
    }
}

/// Find the visible sidebar button currently under the pointer instead of trusting a possibly
/// delayed tracking-area callback.
unsafe fn sidebar_button_under_pointer() -> Option<*mut AnyObject> {
    let buttons: Vec<*mut AnyObject> = SIDEBAR_TITLE_LABELS
        .lock()
        .unwrap()
        .keys()
        .copied()
        .map(|button| button as *mut AnyObject)
        .collect();

    buttons.into_iter().find(|&button| {
        let window: *mut AnyObject = msg_send![button, window];
        if window.is_null() {
            return false;
        }
        let visible: bool = msg_send![window, isVisible];
        let hidden: bool = msg_send![button, isHidden];
        if !visible || hidden {
            return false;
        }
        let mouse: NSPoint = msg_send![window, mouseLocationOutsideOfEventStream];
        let local: NSPoint = msg_send![
            button,
            convertPoint: mouse,
            fromView: std::ptr::null::<AnyObject>()
        ];
        let bounds: NSRect = msg_send![button, bounds];
        local.x >= bounds.origin.x
            && local.x <= bounds.origin.x + bounds.size.width
            && local.y >= bounds.origin.y
            && local.y <= bounds.origin.y + bounds.size.height
    })
}

/// Apply the semantic row fill and foreground to one concrete sidebar button.
unsafe fn apply_sidebar_hover(button: *mut AnyObject) {
    if button.is_null() {
        return;
    }
    let tag: isize = msg_send![button, tag];
    if tag >= 0 && tag as usize == SIDEBAR_SELECTED.load(Ordering::SeqCst) {
        clear_sidebar_hover();
        set_sidebar_hovered(button, false);
        return;
    }
    let previous = SIDEBAR_HOVERED.swap(button as usize, Ordering::SeqCst) as *mut AnyObject;
    if !previous.is_null() && previous != button {
        set_sidebar_hovered(previous, false);
    }
    set_sidebar_hovered(button, true);
}

pub(super) extern "C" fn sidebar_hover_tracker_mouse_entered(
    _this: *mut AnyObject,
    _cmd: Sel,
    _event: *mut AnyObject,
) {
    callback_guard::void("sidebar_hover_tracker_mouse_entered", || {
        unsafe {
            // Re-entering from the detail pane can skip a child button's mouseEntered callback. Use
            // the current pointer location to restore the actual row instead of the stale last row.
            if let Some(button) = sidebar_button_under_pointer() {
                apply_sidebar_hover(button);
            } else {
                clear_sidebar_hover();
            }
        }
    });
}

pub(super) extern "C" fn sidebar_hover_tracker_mouse_exited(
    _this: *mut AnyObject,
    _cmd: Sel,
    _event: *mut AnyObject,
) {
    callback_guard::void("sidebar_hover_tracker_mouse_exited", || unsafe {
        clear_sidebar_hover();
    });
}

pub(super) fn sidebar_hover_tracker_class() -> *mut AnyObject {
    static CLASS: OnceLock<StaticClass> = OnceLock::new();
    StaticClass::register_once(&CLASS, c"OhMyTabSidebarHoverTracker", || {
        build_class(
            c"OhMyTabSidebarHoverTracker",
            class!(NSObject),
            |builder| unsafe {
                builder.add_method::<AnyObject, _>(
                    sel!(mouseEntered:),
                    sidebar_hover_tracker_mouse_entered
                        as unsafe extern "C" fn(*mut AnyObject, Sel, *mut AnyObject),
                );
                builder.add_method::<AnyObject, _>(
                    sel!(mouseExited:),
                    sidebar_hover_tracker_mouse_exited
                        as unsafe extern "C" fn(*mut AnyObject, Sel, *mut AnyObject),
                );
            },
        )
    })
    .0 as *mut AnyObject
}

/// Horizontal padding inside one sidebar item, from the mockup's
/// `.nav-item { padding: 0 var(--sp-2) }` (`--sp-2: 8px`).
pub(super) const SIDEBAR_ITEM_PAD_X: f64 = 8.0;
/// The mockup's `.nav-icon { width: 17px; height: 17px }`.
pub(super) const SIDEBAR_ICON_SIZE: f64 = 17.0;
/// Gap between a sidebar item's icon and its label (`.nav-item { gap: var(--sp-2) }`).
pub(super) const SIDEBAR_ICON_LABEL_GAP: f64 = 8.0;
/// Leading x of a sidebar item's label: one item padding, the icon box, and the icon/label gap.
pub(super) const SIDEBAR_LABEL_X: f64 =
    SIDEBAR_ITEM_PAD_X + SIDEBAR_ICON_SIZE + SIDEBAR_ICON_LABEL_GAP;
/// Trailing inset of a sidebar item's label; keeps text off the item's right edge.
pub(super) const SIDEBAR_LABEL_TRAILING_INSET: f64 = 8.0;

/// Measure one shared row height for all localized sidebar titles.
pub(super) unsafe fn settings_sidebar_required_row_height(width: f64, titles: &[String]) -> f64 {
    let label_width = (width - SIDEBAR_LABEL_X - SIDEBAR_LABEL_TRAILING_INSET).max(1.0);
    let field: *mut AnyObject = msg_send![class!(NSTextField), alloc];
    let field: *mut AnyObject = msg_send![
        field,
        initWithFrame: NSRect::new(
            NSPoint::new(0.0, 0.0),
            NSSize::new(label_width, 38.0),
        )
    ];
    let _: () = msg_send![field, setBezeled: false];
    let _: () = msg_send![field, setDrawsBackground: false];
    let _: () = msg_send![field, setEditable: false];
    let _: () = msg_send![field, setSelectable: false];
    let _: () = msg_send![field, setUsesSingleLineMode: false];
    let _: () = msg_send![field, setLineBreakMode: 0isize]; // NSLineBreakByWordWrapping
    if msg_send![field, respondsToSelector: sel!(setMaximumNumberOfLines:)] {
        let _: () = msg_send![field, setMaximumNumberOfLines: 2isize];
    }
    let _: () = msg_send![field, setPreferredMaxLayoutWidth: label_width];

    // One-line items keep the mockup's `.nav-item { height: 35px }`; a title that wraps to a
    // second line grows the shared row rather than being clipped.
    let mut required_height = 35.0f64;
    for title in titles {
        let title_ns = make_nsstring(title);
        let _: () = msg_send![field, setStringValue: title_ns];
        CFRelease(title_ns as *const c_void);
        let font: *mut AnyObject = msg_send![class!(NSFont), systemFontOfSize: crate::theme::FONT_CONTROL, weight: crate::theme::FONT_WEIGHT_REGULAR];
        let _: () = msg_send![field, setFont: font];
        let measured: NSSize = msg_send![field, sizeThatFits: NSSize::new(label_width, 10_000.0)];
        if measured.height.is_finite() && measured.height > 0.0 {
            // Keep a little vertical breathing room around two wrapped lines; the 35pt floor is
            // the design's one-line item height.
            required_height = required_height.max((measured.height + 8.0).ceil());
        }
    }
    release_obj(field);
    required_height
}

/// Measure the full, wrapped text through TextKit using the label's actual attributed paragraph
/// styles, so the layout smoke catches both clipping and a missing line-height attribute.
pub(crate) unsafe fn full_wrapped_text_size(label: *mut AnyObject, width: f64) -> Option<NSSize> {
    if label.is_null() {
        return None;
    }
    let attributed: *mut AnyObject = msg_send![label, attributedStringValue];
    let (used, fragments) = textkit_line_fragments(attributed, width)?;
    // A multiline role may use a short localized string that occupies only one line. The style
    // guide assigns its larger line box to wrapped text; single rendered lines keep their native
    // frame and are not failures of the multiline height check.
    if fragments.len() <= 1 {
        return None;
    }
    (used.size.width.is_finite() && used.size.height.is_finite()).then_some(used.size)
}

pub(crate) unsafe fn textkit_line_fragments(
    attributed: *mut AnyObject,
    width: f64,
) -> Option<(NSRect, Vec<NSRect>)> {
    if attributed.is_null() {
        return None;
    }
    let text_length: usize = msg_send![attributed, length];
    if text_length == 0 {
        return None;
    }
    let storage: *mut AnyObject = msg_send![class!(NSTextStorage), alloc];
    let storage: *mut AnyObject = msg_send![storage, initWithAttributedString: attributed];
    let layout: *mut AnyObject = msg_send![class!(NSLayoutManager), alloc];
    let layout: *mut AnyObject = msg_send![layout, init];
    let container: *mut AnyObject = msg_send![class!(NSTextContainer), alloc];
    let container: *mut AnyObject = msg_send![
        container,
        initWithContainerSize: NSSize::new(width.max(1.0), 100_000.0)
    ];
    let _: () = msg_send![container, setLineFragmentPadding: 0.0f64];
    let _: () = msg_send![storage, addLayoutManager: layout];
    let _: () = msg_send![layout, addTextContainer: container];
    let _: () = msg_send![layout, ensureLayoutForTextContainer: container];
    let used: NSRect = msg_send![layout, usedRectForTextContainer: container];
    let glyph_count: usize = msg_send![layout, numberOfGlyphs];
    let mut fragments = Vec::new();
    let mut glyph_index = 0usize;
    while glyph_index < glyph_count {
        let mut glyph_range = NSRange::new(0, 0);
        let fragment: NSRect = msg_send![
            layout,
            lineFragmentRectForGlyphAtIndex: glyph_index,
            effectiveRange: &mut glyph_range as *mut NSRange
        ];
        if glyph_range.length == 0 {
            break;
        }
        fragments.push(fragment);
        glyph_index = glyph_range.location + glyph_range.length;
    }
    release_obj(container);
    release_obj(layout);
    release_obj(storage);
    Some((used, fragments))
}

/// Exercise the same NSTextField attributed-string path used by wrapping UI without opening a
/// window or taking keyboard focus. The settings and update-prompt smoke runners share this gate.
pub(crate) unsafe fn smoke_text_field_line_fragments() -> bool {
    crate::debug_assert_main_thread();
    let text = make_nsstring("中文 wrapping line 中文 wrapping line");
    let paragraph_key = make_nsstring("NSParagraphStyle");
    let mut ok = true;
    for (size, ratio) in [
        (
            crate::theme::FONT_CAPTION,
            crate::theme::LINE_HEIGHT_CAPTION_RATIO,
        ),
        (
            crate::theme::FONT_CONTROL,
            crate::theme::LINE_HEIGHT_BODY_RATIO,
        ),
        (
            crate::theme::FONT_PAGE_TITLE,
            crate::theme::LINE_HEIGHT_TITLE_RATIO,
        ),
    ] {
        let field: *mut AnyObject = msg_send![class!(NSTextField), alloc];
        let field: *mut AnyObject = msg_send![
            field,
            initWithFrame: NSRect::new(NSPoint::new(0.0, 0.0), NSSize::new(90.0, 100.0))
        ];
        let _: () = msg_send![field, setStringValue: text];
        let font: *mut AnyObject = msg_send![class!(NSFont), systemFontOfSize: size];
        let _: () = msg_send![field, setFont: font];
        let _: () = msg_send![field, setUsesSingleLineMode: false];
        let _: () = msg_send![field, setLineBreakMode: 0isize];
        let _: () = msg_send![field, setMaximumNumberOfLines: 0isize];
        crate::ffi::set_text_field_line_height(field, crate::theme::line_height(size, ratio));

        let attributed: *mut AnyObject = msg_send![field, attributedStringValue];
        let mut attribute_range = NSRange::new(0, 0);
        let style: *mut AnyObject = msg_send![
            attributed,
            attribute: paragraph_key,
            atIndex: 0usize,
            effectiveRange: &mut attribute_range as *mut NSRange
        ];
        let expected = crate::theme::line_height(size, ratio);
        let actual_min = if style.is_null() {
            f64::NAN
        } else {
            msg_send![style, minimumLineHeight]
        };
        let actual_max = if style.is_null() {
            f64::NAN
        } else {
            msg_send![style, maximumLineHeight]
        };
        let Some((_, fragments)) = textkit_line_fragments(attributed, 90.0) else {
            log_info!("[line-height-smoke] no TextKit fragments for {size:.1}pt field");
            ok = false;
            release_obj(field);
            continue;
        };
        if fragments.len() < 2
            || (actual_min - expected).abs() > 0.1
            || (actual_max - expected).abs() > 0.1
            || fragments
                .iter()
                .any(|fragment| (fragment.size.height - expected).abs() > 0.1)
        {
            log_info!(
                "[line-height-smoke] field={size:.1}pt expected={expected:.2}, paragraph={actual_min:.2}/{actual_max:.2}, fragments={:?}",
                fragments.iter().map(|r| r.size.height).collect::<Vec<_>>()
            );
            ok = false;
        }
        release_obj(field);
    }

    // Mirror the sidebar lifecycle: the label starts empty, receives its title through the
    // appearance setter, then is restyled when hover changes its foreground color.
    let sidebar_title = "侧边栏标题 Sidebar title wrapping check";
    let sidebar_field: *mut AnyObject = msg_send![class!(NSTextField), alloc];
    let sidebar_field: *mut AnyObject = msg_send![
        sidebar_field,
        initWithFrame: NSRect::new(NSPoint::new(0.0, 0.0), NSSize::new(90.0, 80.0))
    ];
    let _: () = msg_send![sidebar_field, setUsesSingleLineMode: false];
    let _: () = msg_send![sidebar_field, setLineBreakMode: 0isize];
    let _: () = msg_send![sidebar_field, setMaximumNumberOfLines: 2isize];
    if msg_send![sidebar_field, respondsToSelector: sel!(setTruncatesLastVisibleLine:)] {
        let _: () = msg_send![sidebar_field, setTruncatesLastVisibleLine: true];
    }
    let sidebar_font: *mut AnyObject =
        msg_send![class!(NSFont), systemFontOfSize: crate::theme::FONT_CONTROL];
    let mut sidebar_ok = true;
    for color in [
        settings_text_color(SettingsTextRole::Sidebar),
        settings_text_color(SettingsTextRole::Primary),
    ] {
        set_sidebar_title_appearance(sidebar_field, sidebar_title, sidebar_font, color);
        let attributed: *mut AnyObject = msg_send![sidebar_field, attributedStringValue];
        let mut attribute_range = NSRange::new(0, 0);
        let style: *mut AnyObject = msg_send![
            attributed,
            attribute: paragraph_key,
            atIndex: 0usize,
            effectiveRange: &mut attribute_range as *mut NSRange
        ];
        let expected = crate::theme::line_height(
            crate::theme::FONT_CONTROL,
            crate::theme::LINE_HEIGHT_BODY_RATIO,
        );
        let actual_min = if style.is_null() {
            f64::NAN
        } else {
            msg_send![style, minimumLineHeight]
        };
        let actual_max = if style.is_null() {
            f64::NAN
        } else {
            msg_send![style, maximumLineHeight]
        };
        let fragments = textkit_line_fragments(attributed, 90.0);
        let fits = fragments.is_some_and(|(_, fragments)| {
            fragments.len() >= 2
                && fragments
                    .iter()
                    .all(|fragment| (fragment.size.height - expected).abs() <= 0.1)
        });
        if (actual_min - expected).abs() > 0.1 || (actual_max - expected).abs() > 0.1 || !fits {
            log_info!(
                "[line-height-smoke] sidebar title lost paragraph style after appearance update: paragraph={actual_min:.2}/{actual_max:.2}, expected={expected:.2}, wraps={fits}"
            );
            sidebar_ok = false;
        }
    }
    if !sidebar_ok {
        ok = false;
    }
    release_obj(sidebar_field);
    CFRelease(paragraph_key as *const c_void);
    CFRelease(text as *const c_void);
    ok
}

/// The tracker rect arrives precomputed against the live entry count (see
/// sidebar_tracking_rect in the component layer), so it can never drift behind the
/// sidebar's rows again -- the previous hardcoded 6-row rect left the 7th entry
/// outside the tracker, leaving a row's hover fill active after the pointer left.
pub(super) unsafe fn make_sidebar_hover_tracking(parent: *mut AnyObject, rect: NSRect) {
    let tracker: *mut AnyObject = msg_send![sidebar_hover_tracker_class(), alloc];
    let tracker: *mut AnyObject = msg_send![tracker, init];
    let tracking: *mut AnyObject = msg_send![class!(NSTrackingArea), alloc];
    let tracking: *mut AnyObject = msg_send![
        tracking,
        initWithRect: rect,
        options: 0x01u64 | 0x80u64,
        owner: tracker,
        userInfo: std::ptr::null::<AnyObject>()
    ];
    let _: () = msg_send![parent, addTrackingArea: tracking];
    release_obj(tracking);

    // NSTrackingArea does not provide ownership suitable for this raw-pointer registry; keep one
    // explicit +1 until the next sidebar is built, then release the previous tracker.
    if let Some(previous) = SIDEBAR_HOVER_TRACKER
        .lock()
        .unwrap()
        .replace(ObjPtr::new(tracker))
    {
        release_obj(previous.0);
    }
}

pub(super) extern "C" fn sidebar_button_mouse_entered(
    this: *mut AnyObject,
    _cmd: Sel,
    _event: *mut AnyObject,
) {
    callback_guard::void("sidebar_button_mouse_entered", || {
        unsafe {
            let button = this;
            // Tracking callbacks may arrive after the pointer has moved into another pane or row.
            let current = sidebar_button_under_pointer();
            if current != Some(button) {
                if let Some(current) = current {
                    apply_sidebar_hover(current);
                } else {
                    clear_sidebar_hover();
                }
                return;
            }
            apply_sidebar_hover(button);
        }
    });
}

pub(super) extern "C" fn sidebar_button_mouse_exited(
    this: *mut AnyObject,
    _cmd: Sel,
    _event: *mut AnyObject,
) {
    callback_guard::void("sidebar_button_mouse_exited", || unsafe {
        let button = this;
        let tag: isize = msg_send![button, tag];
        if tag >= 0 && tag as usize == SIDEBAR_SELECTED.load(Ordering::SeqCst) {
            return;
        }
        set_sidebar_hovered(button, false);
        SIDEBAR_HOVERED
            .compare_exchange(button as usize, 0, Ordering::SeqCst, Ordering::SeqCst)
            .ok();
    });
}

pub(super) fn sidebar_button_class() -> *mut AnyObject {
    static CLASS: OnceLock<StaticClass> = OnceLock::new();
    StaticClass::register_once(&CLASS, c"OhMyTabSidebarButton", || {
        build_class(
            c"OhMyTabSidebarButton",
            class!(NSButton),
            |builder| unsafe {
                builder.add_method::<AnyObject, _>(
                    sel!(mouseEntered:),
                    sidebar_button_mouse_entered
                        as unsafe extern "C" fn(*mut AnyObject, Sel, *mut AnyObject),
                );
                builder.add_method::<AnyObject, _>(
                    sel!(mouseExited:),
                    sidebar_button_mouse_exited
                        as unsafe extern "C" fn(*mut AnyObject, Sel, *mut AnyObject),
                );
            },
        )
    })
    .0 as *mut AnyObject
}

pub(super) fn external_link_button_class() -> *mut AnyObject {
    static CLASS: OnceLock<StaticClass> = OnceLock::new();
    StaticClass::register_once(&CLASS, c"OhMyTabExternalLinkButton", || {
        build_class(
            c"OhMyTabExternalLinkButton",
            class!(NSTextField),
            |builder| unsafe {
                builder.add_method::<AnyObject, _>(
                    sel!(mouseDown:),
                    external_link_mouse_down
                        as unsafe extern "C" fn(*mut AnyObject, Sel, *mut AnyObject),
                );
                builder.add_method::<AnyObject, _>(
                    sel!(mouseEntered:),
                    external_link_mouse_entered
                        as unsafe extern "C" fn(*mut AnyObject, Sel, *mut AnyObject),
                );
                builder.add_method::<AnyObject, _>(
                    sel!(mouseExited:),
                    external_link_mouse_exited
                        as unsafe extern "C" fn(*mut AnyObject, Sel, *mut AnyObject),
                );
            },
        )
    })
    .0 as *mut AnyObject
}

/// Build a read-only value label for a standard settings row.
pub(super) unsafe fn make_value_label(
    x: f64,
    y: f64,
    w: f64,
    h: f64,
    value: &str,
) -> *mut AnyObject {
    make_label_with_role(x, y, w, h, value, SettingsTextRole::Primary)
}

/// The same read-only label with an explicit text role. A panel's leading column is secondary
/// chrome while the value beside it is primary text, so both need the one shared construction
/// rather than a per-call-site copy of its font/truncation/tooltip rules.
pub(super) unsafe fn make_label_with_role(
    x: f64,
    y: f64,
    w: f64,
    h: f64,
    value: &str,
    role: SettingsTextRole,
) -> *mut AnyObject {
    let label: *mut AnyObject = msg_send![class!(NSTextField), alloc];
    // Height is whatever the caller asks for: a slider readout is only 18pt, so no full-control
    // minimum is enforced here.
    let label: *mut AnyObject =
        msg_send![label, initWithFrame: NSRect::new(NSPoint::new(x, y), NSSize::new(w, h))];
    set_field(label, value);
    let _: () = msg_send![label, setBezeled: false];
    let _: () = msg_send![label, setDrawsBackground: false];
    let _: () = msg_send![label, setEditable: false];
    let _: () = msg_send![label, setSelectable: false];
    let _: () = msg_send![label, setUsesSingleLineMode: true];
    let _: () = msg_send![label, setLineBreakMode: 4isize]; // NSLineBreakByTruncatingTail
    let _: () = msg_send![label, setAlignment: -1isize]; // NSTextAlignmentNatural
    if !value.is_empty() {
        let tooltip = make_nsstring(value);
        let _: () = msg_send![label, setToolTip: tooltip];
        CFRelease(tooltip as *const c_void);
    }
    let font: *mut AnyObject =
        msg_send![class!(NSFont), systemFontOfSize: crate::theme::FONT_CONTROL];
    let _: () = msg_send![label, setFont: font];
    apply_settings_text_role(label, role);
    label
}

/// Set a page heading with the tracking specified by the page-title type role.
pub(super) unsafe fn set_page_title_text(label: *mut AnyObject, text: &str) {
    // `systemFontOfSize:weight:` uses the same native SF family as the design's
    // `SF Pro Display` / `SF Pro Text` stack and lets the CJK system fallback match too.
    let font: *mut AnyObject = msg_send![
        class!(NSFont),
        systemFontOfSize: crate::theme::FONT_PAGE_TITLE,
        weight: crate::theme::FONT_WEIGHT_PAGE_TITLE
    ];
    let tracking: *mut AnyObject = msg_send![class!(NSNumber), numberWithDouble: -0.4f64];
    let attributes: *mut AnyObject = msg_send![class!(NSMutableDictionary), alloc];
    let attributes: *mut AnyObject = msg_send![attributes, init];
    let paragraph: *mut AnyObject = msg_send![class!(NSMutableParagraphStyle), alloc];
    let paragraph: *mut AnyObject = msg_send![paragraph, init];
    let line_height = crate::theme::line_height(
        crate::theme::FONT_PAGE_TITLE,
        crate::theme::LINE_HEIGHT_TITLE_RATIO,
    );
    let _: () = msg_send![paragraph, setMinimumLineHeight: line_height];
    let _: () = msg_send![paragraph, setMaximumLineHeight: line_height];
    let _: () = msg_send![attributes, setObject: font, forKey: NSFontAttributeName];
    let _: () = msg_send![attributes, setObject: tracking, forKey: NSKernAttributeName];
    let paragraph_key = make_nsstring("NSParagraphStyle");
    let _: () = msg_send![attributes, setObject: paragraph, forKey: paragraph_key];
    CFRelease(paragraph_key as *const c_void);
    let value = make_nsstring(text);
    let attributed: *mut AnyObject = msg_send![class!(NSAttributedString), alloc];
    let attributed: *mut AnyObject =
        msg_send![attributed, initWithString: value, attributes: attributes];
    CFRelease(value as *const c_void);
    release_obj(attributes);
    release_obj(paragraph);
    let _: () = msg_send![label, setAttributedStringValue: attributed];
    release_obj(attributed);
}

/// Build a read-only external-link control for a standard settings row.
pub(super) unsafe fn make_external_link(
    x: f64,
    y: f64,
    w: f64,
    h: f64,
    title: &str,
    tag: isize,
) -> *mut AnyObject {
    let link: *mut AnyObject = msg_send![external_link_button_class(), alloc];
    let link: *mut AnyObject = msg_send![
        link,
        initWithFrame: NSRect::new(NSPoint::new(x, y), NSSize::new(w, h))
    ];
    set_field(link, title);
    let _: () = msg_send![link, setTag: tag];
    let _: () = msg_send![link, setBezeled: false];
    let _: () = msg_send![link, setDrawsBackground: false];
    let _: () = msg_send![link, setEditable: false];
    let _: () = msg_send![link, setSelectable: false];
    let _: () = msg_send![link, setAlignment: -1isize]; // NSTextAlignmentNatural
    let _: () = msg_send![link, setUsesSingleLineMode: true];
    let _: () = msg_send![link, setLineBreakMode: 4isize]; // NSLineBreakByTruncatingTail
    let font: *mut AnyObject =
        msg_send![class!(NSFont), systemFontOfSize: crate::theme::FONT_CONTROL];
    let _: () = msg_send![link, setFont: font];
    apply_settings_text_role(link, SettingsTextRole::Link);
    let tracking: *mut AnyObject = msg_send![class!(NSTrackingArea), alloc];
    let tracking: *mut AnyObject = msg_send![
        tracking,
        initWithRect: NSRect::new(NSPoint::new(0.0, 0.0), NSSize::new(w, h)),
        options: 0x01u64 | 0x80u64 | 0x200u64,
        owner: link,
        userInfo: std::ptr::null::<AnyObject>()
    ];
    let _: () = msg_send![link, addTrackingArea: tracking];
    release_obj(tracking);
    link
}

/// Create a system-symbol image with an explicit size shared by menu items and row views.
pub(super) unsafe fn make_symbol_image(symbol: &str, size: NSSize) -> *mut AnyObject {
    let symbol_ns = make_nsstring(symbol);
    let image: *mut AnyObject = msg_send![
        class!(NSImage),
        imageWithSystemSymbolName: symbol_ns,
        accessibilityDescription: std::ptr::null::<AnyObject>()
    ];
    CFRelease(symbol_ns as *const c_void);
    if !image.is_null() {
        let _: () = msg_send![image, setSize: size];
    }
    image
}

/// Create an image view for a system symbol used inside a settings row.
pub(super) unsafe fn make_symbol_image_view(symbol: &str, frame: NSRect) -> *mut AnyObject {
    let image = make_symbol_image(symbol, frame.size);
    let icon_view: *mut AnyObject = msg_send![class!(NSImageView), alloc];
    let icon_view: *mut AnyObject = msg_send![icon_view, initWithFrame: frame];
    if !image.is_null() {
        let _: () = msg_send![icon_view, setImage: image];
    }
    let _: () = msg_send![icon_view, setImageScaling: 3isize];
    let _: () = msg_send![icon_view, setEditable: false];
    let _: () = msg_send![icon_view, setWantsLayer: false];
    let tint = crate::ffi::hex_to_ns_color(settings_palette().primary_text);
    let _: () = msg_send![icon_view, setContentTintColor: tint];
    icon_view
}

// bundle_info_string now lives in ffi.rs

pub(super) fn about_header_click_view_class() -> *mut AnyObject {
    static CLASS: OnceLock<StaticClass> = OnceLock::new();
    StaticClass::register_once(&CLASS, c"OhMyTabAboutHeaderClickView", || {
        build_class(
            c"OhMyTabAboutHeaderClickView",
            class!(NSView),
            |builder| unsafe {
                builder.add_method::<AnyObject, _>(
                    sel!(mouseDown:),
                    about_header_click_view_mouse_down
                        as unsafe extern "C" fn(*mut AnyObject, Sel, *mut AnyObject),
                );
            },
        )
    })
    .0 as *mut AnyObject
}

/// Count clicks on the About header and reveal the bundle build number after five consecutive clicks.
pub(crate) extern "C" fn on_about_header_click(
    _self: *mut c_void,
    _cmd: Sel,
    _sender: *mut c_void,
) {
    callback_guard::void("on_about_header_click", || {
        let now = Instant::now();
        let revealed = {
            let mut clicks = ABOUT_HEADER_CLICKS.lock().unwrap();
            let within_window = clicks
                .1
                .is_some_and(|last| now.duration_since(last) <= ABOUT_HEADER_CLICK_WINDOW);
            clicks.0 = if within_window {
                clicks.0.saturating_add(1)
            } else {
                1
            };
            clicks.1 = Some(now);
            if clicks.0 >= 5 {
                clicks.0 = 0;
                clicks.1 = None;
                true
            } else {
                false
            }
        };

        if !revealed {
            return;
        }

        unsafe {
            let build_version = bundle_info_string("CFBundleVersion");
            if build_version.is_empty() {
                return;
            }
            super::with_settings_ui(|ui| {
                let Some(ui) = ui.as_ref() else {
                    return;
                };
                set_field(
                    ui.about_subtitle,
                    tf(
                        "settings.version_label_with_build",
                        &[
                            ("version", env!("CARGO_PKG_VERSION")),
                            ("build", &build_version),
                        ],
                    ),
                );
            });
        }
    });
}

pub(super) extern "C" fn about_header_click_view_mouse_down(
    _self: *mut AnyObject,
    _cmd: Sel,
    _event: *mut AnyObject,
) {
    callback_guard::void("about_header_click_view_mouse_down", || {
        on_about_header_click(std::ptr::null_mut(), sel!(mouseDown:), std::ptr::null_mut());
    });
}

/// Set a text field's value from anything Displayable, releasing the temp NSString.
pub(super) unsafe fn set_field(field: *mut AnyObject, val: impl std::fmt::Display) {
    // objc2 asserts on a nil receiver, and a settings row can legitimately be absent: the refreshers
    // walk every known control by id, so a row retired from the page leaves a null handle behind.
    // Writing to it would panic the whole settings window over a control nobody can see.
    if field.is_null() {
        return;
    }
    let s = format!("{}", val);
    let ns = make_nsstring(&s);
    let _: () = msg_send![field, setStringValue: ns];
    CFRelease(ns as *const c_void);
}

/// NSTextFieldCell keeps a fixed baseline for single-line controls. Our settings rows are taller
/// than that standard control height, so use a small cell subclass that gives AppKit a centered
/// 22pt drawing rect inside the full row. The field editor must still receive AppKit's original
/// bounding rect: `selectWithFrame:` is also used for double-click word selection, and passing the
/// compact drawing rect makes the editor jump toward the cell's upper-left corner.
/// The cell class handle, so the super dispatches can name the class that defined the overrides.
pub(super) fn centered_text_field_cell_class_handle() -> StaticClass {
    static CELL_CLASS: OnceLock<StaticClass> = OnceLock::new();
    StaticClass::register_once(&CELL_CLASS, c"OhMyTabCenteredTextFieldCell", || {
        build_class(
            c"OhMyTabCenteredTextFieldCell",
            class!(NSTextFieldCell),
            |builder| unsafe {
                builder.add_method::<AnyObject, _>(
                    sel!(drawInteriorWithFrame:inView:),
                    centered_text_field_cell_draw_interior
                        as unsafe extern "C" fn(*mut AnyObject, Sel, NSRect, *mut AnyObject),
                );
                // The selector has exactly three object parameters: view, editor, and delegate.
                builder.add_method::<AnyObject, _>(
                    sel!(selectWithFrame:inView:editor:delegate:start:length:),
                    centered_text_field_cell_select
                        as unsafe extern "C" fn(
                            *mut AnyObject,
                            Sel,
                            NSRect,
                            *mut AnyObject,
                            *mut AnyObject,
                            *mut AnyObject,
                            isize,
                            isize,
                        ),
                );
                // AppKit returns the configured NSText; its return type must match the IMP ABI.
                builder.add_method::<AnyObject, _>(
                    sel!(setUpFieldEditorAttributes:),
                    centered_text_field_cell_setup_editor
                        as unsafe extern "C" fn(
                            *mut AnyObject,
                            Sel,
                            *mut AnyObject,
                        ) -> *mut AnyObject,
                );
            },
        )
    })
}

pub(super) unsafe fn centered_text_field_cell_class() -> *mut AnyObject {
    centered_text_field_cell_class_handle().0 as *mut AnyObject
}

pub(super) fn centered_text_field_cell_frame(bounds: NSRect) -> NSRect {
    let text_h = bounds.size.height.min(22.0);
    // The cell draws its baseline a few points above the geometric center of the 22pt rect, so
    // after centering the rect in the taller settings row a POSITIVE offset shifts the drawing
    // rect DOWN to compensate (the old +1 left the glyphs a touch high; a negative value pushed
    // them further up).
    let baseline_offset = if bounds.size.height > text_h {
        2.0
    } else {
        0.0
    };
    let horizontal_inset = bounds.size.width.min(8.0);
    NSRect::new(
        NSPoint::new(
            bounds.origin.x + horizontal_inset,
            bounds.origin.y + (bounds.size.height - text_h) / 2.0 + baseline_offset,
        ),
        NSSize::new(
            (bounds.size.width - horizontal_inset * 2.0).max(1.0),
            text_h,
        ),
    )
}

fn centered_text_field_editor_vertical_inset(bounds: NSRect) -> f64 {
    centered_text_field_cell_frame(bounds).origin.y - bounds.origin.y
}

pub(super) unsafe fn centered_text_field_cell_super_draw(
    cell: *mut AnyObject,
    rect: NSRect,
    view: *mut AnyObject,
) {
    type F = unsafe extern "C" fn(*mut ObjcSuper, Sel, NSRect, *mut AnyObject) -> ();
    let mut sup =
        ObjcSuper::for_defined_class(cell as *mut c_void, centered_text_field_cell_class_handle());
    let send: F = std::mem::transmute(objc_msgSendSuper as *const ());
    send(&mut sup, sel!(drawInteriorWithFrame:inView:), rect, view);
}

pub(super) extern "C" fn centered_text_field_cell_draw_interior(
    this: *mut AnyObject,
    _cmd: Sel,
    bounds: NSRect,
    view: *mut AnyObject,
) {
    callback_guard::void("centered_text_field_cell_draw_interior", || unsafe {
        centered_text_field_cell_super_draw(this, centered_text_field_cell_frame(bounds), view);
    });
}

pub(super) extern "C" fn centered_text_field_cell_select(
    this: *mut AnyObject,
    _cmd: Sel,
    bounds: NSRect,
    view: *mut AnyObject,
    editor: *mut AnyObject,
    delegate: *mut AnyObject,
    start: isize,
    length: isize,
) {
    callback_guard::void("centered_text_field_cell_select", || {
        unsafe {
            type F = unsafe extern "C" fn(
                *mut ObjcSuper,
                Sel,
                NSRect,
                *mut AnyObject,
                *mut AnyObject,
                *mut AnyObject,
                isize,
                isize,
            ) -> ();
            let mut sup = ObjcSuper::for_defined_class(
                this as *mut c_void,
                centered_text_field_cell_class_handle(),
            );
            let send: F = std::mem::transmute(objc_msgSendSuper as *const ());
            send(
                &mut sup,
                sel!(selectWithFrame:inView:editor:delegate:start:length:),
                // `bounds` is the cell's full bounding rectangle. Do not pass the compact drawing
                // rect here: AppKit reuses this method for double-click selection and positions the
                // field editor from the rectangle it receives.
                bounds,
                view,
                editor,
                delegate,
                start,
                length,
            );
        }
    });
}

/// Keep AppKit's field editor aligned with the cell's normal drawing baseline. The editor is an
/// NSTextView and otherwise draws a single-line value from its own top-left origin, which is most
/// visible after a double-click when AppKit reuses the editor for word selection.
pub(super) extern "C" fn centered_text_field_cell_setup_editor(
    this: *mut AnyObject,
    _cmd: Sel,
    editor: *mut AnyObject,
) -> *mut AnyObject {
    callback_guard::nil("centered_text_field_cell_setup_editor", || {
        unsafe {
            type F = unsafe extern "C" fn(*mut ObjcSuper, Sel, *mut AnyObject) -> *mut AnyObject;
            let mut sup = ObjcSuper::for_defined_class(
                this as *mut c_void,
                centered_text_field_cell_class_handle(),
            );
            let send: F = std::mem::transmute(objc_msgSendSuper as *const ());
            let configured_editor = send(&mut sup, sel!(setUpFieldEditorAttributes:), editor);

            let editor = configured_editor;
            if editor.is_null() {
                return configured_editor;
            }
            let _: () = msg_send![editor, setAlignment: 0isize]; // NSTextAlignmentLeft
            let _: () = msg_send![editor, setVerticallyResizable: false];
            let _: () = msg_send![editor, setHorizontallyResizable: true];
            if msg_send![editor, respondsToSelector: sel!(setTextContainerInset:)] {
                // Match the editor's vertical inset to the idle cell's draw-rect origin so changing a
                // control's height cannot shift its text between display and editing states.
                let control_view: *mut AnyObject = msg_send![this, controlView];
                let bounds = if control_view.is_null() {
                    NSRect::new(
                        NSPoint::new(0.0, 0.0),
                        NSSize::new(1.0, super::components::SettingsLayout::CONTROL_H),
                    )
                } else {
                    msg_send![control_view, bounds]
                };
                let vertical_inset = centered_text_field_editor_vertical_inset(bounds);
                let _: () =
                    msg_send![editor, setTextContainerInset: NSSize::new(8.0, vertical_inset)];
            }
            configured_editor
        }
    })
}

/// Editable text field (alloc +1; caller owns or releases after adding to a parent).
pub(super) unsafe fn make_text_input(
    x: f64,
    y: f64,
    w: f64,
    h: f64,
    value: &str,
) -> *mut AnyObject {
    let field: *mut AnyObject = msg_send![class!(NSTextField), alloc];
    let field: *mut AnyObject =
        msg_send![field, initWithFrame: NSRect::new(NSPoint::new(x, y), NSSize::new(w, h))];
    let ns = make_nsstring(value);
    let cell: *mut AnyObject = msg_send![centered_text_field_cell_class(), alloc];
    let cell: *mut AnyObject = msg_send![cell, initTextCell: ns];
    let _: () = msg_send![field, setCell: cell];
    release_obj(cell);
    let _: () = msg_send![field, setStringValue: ns];
    CFRelease(ns as *const c_void);
    let _: () = msg_send![field, setBezeled: false];
    // Replacing NSTextField's cell resets the field's editability flags on some macOS versions.
    // Restore them explicitly so a click still opens the field editor and accepts typing.
    let _: () = msg_send![field, setEditable: true];
    let _: () = msg_send![field, setSelectable: true];
    // Keep the caret while replacing AppKit's borderless blue outline with the documented 2pt
    // inset accent focus ring (design-style §9).
    let _: () = msg_send![field, setFocusRingType: 1isize]; // NSFocusRingTypeNone
    let _: () = msg_send![field, setDelegate: settings_text_field_delegate()];
    // Treat the value as a single line so AppKit centers its baseline in the 32pt row,
    // matching the vertical alignment of the popup controls beside it.
    let _: () = msg_send![field, setUsesSingleLineMode: true];
    // `scrollable` belongs to NSTextFieldCell rather than NSTextField.  A single-line,
    // scrollable cell uses AppKit's vertically centered editor layout; guard the selector so an
    // older macOS implementation cannot turn this styling hint into a startup crash.
    let cell: *mut AnyObject = msg_send![field, cell];
    if !cell.is_null() {
        let supports_scrollable: bool = msg_send![cell, respondsToSelector: sel!(setScrollable:)];
        if supports_scrollable {
            let _: () = msg_send![cell, setScrollable: true];
        }
    }
    let _: () = msg_send![field, setAlignment: 0isize]; // NSTextAlignmentLeft
                                                        // The rounded layer below is the sole background surface. Keeping the cell background off
                                                        // avoids a second, darker strip when the custom cell draws inside its centered rect.
    let _: () = msg_send![field, setDrawsBackground: false];
    let field_text = settings_text_color(SettingsTextRole::Primary);
    let _: () = msg_send![field, setTextColor: field_text];
    let _: () = msg_send![field, setWantsLayer: true];
    let layer: *mut AnyObject = msg_send![field, layer];
    if !layer.is_null() {
        layer_set_background(
            layer,
            crate::ffi::hex_to_cg_color(settings_palette().field_bg),
        );
        let _: () = msg_send![layer, setCornerRadius: crate::theme::RADIUS_CONTROL];
        let _: () = msg_send![layer, setMasksToBounds: true];
    }
    field
}

pub(super) use super::select::{
    clear_settings_select_registry, make_popup, settings_select_set_item_symbol,
};

/// The mock's `.switch`: 40×24, 18px knob at a 2px inset (CSS `index.html` `.switch::after`).
pub(super) const HTML_SWITCH_W: f64 = 40.0;
pub(super) const HTML_SWITCH_H: f64 = 24.0;
pub(super) const HTML_SWITCH_KNOB_D: f64 = 18.0;

/// The knob's x when the switch is ON, restated for the state-sync smoke's final-state readback
/// (the smoke module sits above `super::super`, so it cannot name the private arithmetic).
pub(crate) const KNOB_ON_X_FOR_CHECK: f64 = HTML_SWITCH_W - HTML_SWITCH_KNOB_D - 2.0;

/// The knob layer of a switch, for the state-sync smoke's final-state readback only. Same lookup
/// as `html_switch_knob`; a pub(crate) alias because window.rs reaches it from outside this module.
pub(crate) unsafe fn html_switch_knob_for_check(button: *mut AnyObject) -> *mut AnyObject {
    html_switch_knob(button)
}
// Keep switches on the same trailing edge as popup fields in the settings column.
pub(super) const HTML_SWITCH_TRAILING_INSET: f64 = 0.0;
const HTML_SWITCH_SPRING_MASS: f64 = 4.0;
const HTML_SWITCH_SPRING_STIFFNESS: f64 = 800.0;
const HTML_SWITCH_SPRING_DAMPING: f64 = 80.0;
const HTML_SWITCH_PRESS_SCALE: f64 = 0.9;
const HTML_SWITCH_MIN_SETTLING_DURATION: f64 = 0.18;
const HTML_SWITCH_PRESS_DURATION: f64 = 0.22;

fn html_switch_spring_duration(settling_duration: f64) -> f64 {
    settling_duration.max(HTML_SWITCH_MIN_SETTLING_DURATION)
}

fn html_switch_track_radius() -> f64 {
    crate::theme::rounded_inset_radius(crate::theme::RADIUS_FULL, HTML_SWITCH_W, HTML_SWITCH_H)
}

fn html_switch_knob_radius() -> f64 {
    crate::theme::rounded_inset_radius(
        crate::theme::RADIUS_FULL,
        HTML_SWITCH_KNOB_D,
        HTML_SWITCH_KNOB_D,
    )
}

/// Return the custom knob layer after the switch has been initialized.
unsafe fn html_switch_knob(button: *mut AnyObject) -> *mut AnyObject {
    let layer: *mut AnyObject = msg_send![button, layer];
    if layer.is_null() {
        return std::ptr::null_mut();
    }
    let sublayers: *mut AnyObject = msg_send![layer, sublayers];
    if sublayers.is_null() {
        return std::ptr::null_mut();
    }
    let count: usize = msg_send![sublayers, count];
    if count == 0 {
        std::ptr::null_mut()
    } else {
        msg_send![sublayers, objectAtIndex: 0usize]
    }
}

pub(super) unsafe fn html_switch_apply_visual(
    button: *mut AnyObject,
    previous_state: Option<isize>,
) {
    let layer: *mut AnyObject = msg_send![button, layer];
    if layer.is_null() {
        return;
    }
    let state: isize = msg_send![button, state];
    let enabled: bool = msg_send![button, isEnabled];
    let palette = settings_palette();
    let track_hex = if state != 0 {
        if enabled {
            palette.accent
        } else {
            palette.switch_on_disabled_track
        }
    } else if enabled {
        palette.switch_off_track
    } else {
        palette.switch_off_disabled_track
    };
    crate::ffi::layer_set_background(layer, crate::ffi::hex_to_cg_color(track_hex));
    let _: () = msg_send![layer, setCornerRadius: html_switch_track_radius()];
    let _: () = msg_send![layer, setMasksToBounds: false];

    let sublayers: *mut AnyObject = msg_send![layer, sublayers];
    let count: usize = if sublayers.is_null() {
        0
    } else {
        msg_send![sublayers, count]
    };
    let knob: *mut AnyObject = if count > 0 {
        msg_send![sublayers, objectAtIndex: 0usize]
    } else {
        let knob: *mut AnyObject = msg_send![class!(CALayer), layer];
        crate::ffi::layer_set_background(knob, crate::ffi::hex_to_cg_color(palette.switch_knob));
        let _: () = msg_send![knob, setCornerRadius: html_switch_knob_radius()];
        let _: () = msg_send![layer, addSublayer: knob];
        knob
    };
    let knob_y = (HTML_SWITCH_H - HTML_SWITCH_KNOB_D) / 2.0;
    let to_x = if state != 0 {
        HTML_SWITCH_W - HTML_SWITCH_KNOB_D - 2.0
    } else {
        2.0
    };
    let from_x = previous_state.map(|previous| {
        if previous != 0 {
            HTML_SWITCH_W - HTML_SWITCH_KNOB_D - 2.0
        } else {
            2.0
        }
    });
    let _: () = msg_send![
        knob,
        setFrame: NSRect::new(
            NSPoint::new(to_x, knob_y),
            NSSize::new(HTML_SWITCH_KNOB_D, HTML_SWITCH_KNOB_D)
        )
    ];

    if let Some(from_x) = from_x.filter(|x| *x != to_x) {
        if crate::theme::reduce_motion_enabled() {
            // `knob` is already the CALayer; `[knob layer]` is not a message CALayer implements (only
            // the class method +layer exists), so the old form trapped with "invalid message send to
            // -[CALayer layer]" on every switch state change under Reduce Motion.
            let _: () = msg_send![knob, removeAllAnimations];
            return;
        }
        let key_path = make_nsstring("position.x");
        let animation: *mut AnyObject = msg_send![
            class!(CASpringAnimation),
            animationWithKeyPath: key_path
        ];
        CFRelease(key_path as *const c_void);
        let from_value: *mut AnyObject =
            msg_send![class!(NSNumber), numberWithDouble: from_x + HTML_SWITCH_KNOB_D / 2.0];
        let to_value: *mut AnyObject =
            msg_send![class!(NSNumber), numberWithDouble: to_x + HTML_SWITCH_KNOB_D / 2.0];
        let _: () = msg_send![animation, setFromValue: from_value];
        let _: () = msg_send![animation, setToValue: to_value];
        let _: () = msg_send![animation, setMass: HTML_SWITCH_SPRING_MASS];
        let _: () = msg_send![animation, setStiffness: HTML_SWITCH_SPRING_STIFFNESS];
        let _: () = msg_send![animation, setDamping: HTML_SWITCH_SPRING_DAMPING];
        let _: () = msg_send![animation, setInitialVelocity: 0.0f64];
        let settling_duration: f64 = msg_send![animation, settlingDuration];
        let _: () =
            msg_send![animation, setDuration: html_switch_spring_duration(settling_duration)];
        let animation_key = make_nsstring("html-switch-position");
        let _: () = msg_send![knob, addAnimation: animation, forKey: animation_key];
        CFRelease(animation_key as *const c_void);
    }
}

/// Give the knob a short press-and-release response when the custom button is clicked.
unsafe fn html_switch_animate_press(button: *mut AnyObject) {
    if crate::theme::reduce_motion_enabled() {
        return;
    }
    let knob = html_switch_knob(button);
    if knob.is_null() {
        return;
    }

    // A keyframe keeps the model transform unchanged, so the switch is ready for the next
    // click even if the next state change arrives before this feedback finishes.
    let key_path = make_nsstring("transform.scale");
    let animation: *mut AnyObject = msg_send![
        class!(CAKeyframeAnimation),
        animationWithKeyPath: key_path
    ];
    CFRelease(key_path as *const c_void);

    let values: *mut AnyObject = msg_send![class!(NSMutableArray), array];
    for scale in [1.0, HTML_SWITCH_PRESS_SCALE, 1.0] {
        let value: *mut AnyObject = msg_send![class!(NSNumber), numberWithDouble: scale];
        let _: () = msg_send![values, addObject: value];
    }
    let _: () = msg_send![animation, setValues: values];
    let _: () = msg_send![animation, setDuration: HTML_SWITCH_PRESS_DURATION];
    let animation_key = make_nsstring("html-switch-press");
    let _: () = msg_send![knob, addAnimation: animation, forKey: animation_key];
    CFRelease(animation_key as *const c_void);
}

pub(super) extern "C" fn html_switch_set_state(this: *mut AnyObject, _cmd: Sel, state: isize) {
    callback_guard::void("html_switch_set_state", || unsafe {
        let button = this;
        let previous_state: isize = msg_send![button, state];
        type SetState = unsafe extern "C" fn(*mut ObjcSuper, Sel, isize);
        let mut sup = ObjcSuper::for_defined_class(this as *mut c_void, html_switch_class_handle());
        let send: SetState = std::mem::transmute(objc_msgSendSuper as *const ());
        send(&mut sup, sel!(setState:), state);
        html_switch_apply_visual(button, (previous_state != state).then_some(previous_state));
    });
}

/// Set a custom switch's state without the spring transition.
///
/// `setState:` is the user gesture's animating path (`html_switch_mouse_down` relies on it). A
/// programmatic fill that lands on a page the user is already looking at -- the lazily
/// materialized mouse page is the only one -- must show the value it found, not replay an
/// off-to-on transition nobody made. Routes through `setState:` so the state and the
/// accessibility value update, then drops the spring it started and repaints the visual at its
/// final position.
///
/// A call whose state already matches must not touch animations: the in-place config refresh
/// echoes the clicked switch back through this function inside the same runloop turn as the
/// click (`apply_config_change` → `refresh_switcher_keystroke_and_mouse_controls_from_config`),
/// and `removeAllAnimations` there killed the press-scale keyframe and the knob spring the click
/// had just started -- the animation never reached a frame. An echo leaves the running
/// animations alone; a real state change has none to preserve (the fill paths call this before
/// the user could have started one).
pub(super) unsafe fn set_switch_state_immediate(button: *mut AnyObject, on: bool) {
    if button.is_null() {
        return;
    }
    let wanted: isize = if on { 1 } else { 0 };
    let current: isize = msg_send![button, state];
    if current == wanted {
        return;
    }
    let _: () = msg_send![button, setState: wanted];
    html_switch_apply_visual(button, None);
    let knob = html_switch_knob(button);
    if !knob.is_null() {
        let _: () = msg_send![knob, removeAllAnimations];
    }
}

/// Refresh the custom switch track whenever its enabled state changes.
pub(super) extern "C" fn html_switch_set_enabled(this: *mut AnyObject, _cmd: Sel, enabled: Bool) {
    callback_guard::void("html_switch_set_enabled", || unsafe {
        let mut sup = ObjcSuper::for_defined_class(this as *mut c_void, html_switch_class_handle());
        type SetEnabled = unsafe extern "C" fn(*mut ObjcSuper, Sel, Bool);
        let send: SetEnabled = std::mem::transmute(objc_msgSendSuper as *const ());
        send(&mut sup, sel!(setEnabled:), enabled);
        html_switch_apply_visual(this, None);
    });
}

/// The switch is rendered entirely by its layer, so toggle the state and dispatch the action
/// explicitly instead of relying on the hidden NSButtonCell drawing/tracking state.
pub(super) extern "C" fn html_switch_mouse_down(
    this: *mut AnyObject,
    _cmd: Sel,
    _event: *mut AnyObject,
) {
    callback_guard::void("html_switch_mouse_down", || {
        unsafe {
            let button = this;
            let enabled: bool = msg_send![button, isEnabled];
            if !enabled {
                return;
            }

            let current: isize = msg_send![button, state];
            let next = if current == 0 { 1isize } else { 0isize };
            html_switch_animate_press(button);
            let _: () = msg_send![button, setState: next];

            // Most settings switches only need their state collected when OK is pressed. The two
            // switches with live behavior have an explicit target/action; dispatch those here.
            let target: *mut AnyObject = msg_send![button, target];
            if !target.is_null() {
                let action: Sel = msg_send![button, action];
                let _: bool = msg_send![button, sendAction: action, to: target];
            }
        }
    });
}

/// Design-style §10 requires a hit target of at least 28x28 while §9 fixes the visible track at
/// 38x22. AppKit routes `mouseDown:` to the view whose `hitTest:` contains the point, so accept
/// points inside a transparent 28pt-tall rect centred on the track; the track stays 38x22.
pub(super) extern "C" fn html_switch_hit_test(
    this: *mut AnyObject,
    _cmd: Sel,
    point: NSPoint,
) -> *mut AnyObject {
    callback_guard::nil("html_switch_hit_test", || unsafe {
        let button = this;
        let superview: *mut AnyObject = msg_send![button, superview];
        let local: NSPoint = if superview.is_null() {
            point
        } else {
            msg_send![button, convertPoint: point, fromView: superview]
        };
        let bounds: NSRect = msg_send![button, bounds];
        let hit = switch_hit_bounds(bounds);
        let inside = local.x >= hit.origin.x
            && local.x <= hit.origin.x + hit.size.width
            && local.y >= hit.origin.y
            && local.y <= hit.origin.y + hit.size.height;
        if inside {
            button
        } else {
            std::ptr::null_mut()
        }
    })
}

/// The switch's clickable rect: the visible 40x24 track, transparently padded to at least 28x28
/// (design-style §10) and centred on the track (§9 fixes the visible size).
pub(super) fn switch_hit_bounds(bounds: NSRect) -> NSRect {
    const MIN_HIT: f64 = 28.0;
    let pad_x = ((MIN_HIT - bounds.size.width) / 2.0).max(0.0);
    let pad_y = ((MIN_HIT - bounds.size.height) / 2.0).max(0.0);
    NSRect::new(
        NSPoint::new(bounds.origin.x - pad_x, bounds.origin.y - pad_y),
        NSSize::new(
            bounds.size.width + pad_x * 2.0,
            bounds.size.height + pad_y * 2.0,
        ),
    )
}

extern "C" fn html_switch_become_first_responder(this: *mut AnyObject, _cmd: Sel) -> Bool {
    callback_guard::value("html_switch_become_first_responder", Bool::NO, || {
        unsafe {
            type F = unsafe extern "C" fn(*mut ObjcSuper, Sel) -> Bool;
            let mut sup =
                ObjcSuper::for_defined_class(this as *mut c_void, html_switch_class_handle());
            let send: F = std::mem::transmute(objc_msgSendSuper as *const ());
            let accepted = send(&mut sup, sel!(becomeFirstResponder));
            if accepted.as_bool() {
                // The track layer has no idle border; the 2pt accent ring is the focus indicator.
                apply_inset_focus_ring(this, true, 0, 0.0);
            }
            accepted
        }
    })
}

extern "C" fn html_switch_resign_first_responder(this: *mut AnyObject, _cmd: Sel) -> Bool {
    callback_guard::value("html_switch_resign_first_responder", Bool::NO, || unsafe {
        type F = unsafe extern "C" fn(*mut ObjcSuper, Sel) -> Bool;
        let mut sup = ObjcSuper::for_defined_class(this as *mut c_void, html_switch_class_handle());
        let send: F = std::mem::transmute(objc_msgSendSuper as *const ());
        let accepted = send(&mut sup, sel!(resignFirstResponder));
        if accepted.as_bool() {
            apply_inset_focus_ring(this, false, 0, 0.0);
        }
        accepted
    })
}

/// The class handle, so the super dispatches can name the class that defined the overrides.
pub(super) fn html_switch_class_handle() -> StaticClass {
    static CLASS: OnceLock<StaticClass> = OnceLock::new();
    StaticClass::register_once(&CLASS, c"OhMyTabHtmlSwitch", || {
        build_class(c"OhMyTabHtmlSwitch", class!(NSButton), |builder| unsafe {
            builder.add_method::<AnyObject, _>(
                sel!(setState:),
                html_switch_set_state as unsafe extern "C" fn(*mut AnyObject, Sel, isize),
            );
            builder.add_method::<AnyObject, _>(
                sel!(setEnabled:),
                html_switch_set_enabled as unsafe extern "C" fn(*mut AnyObject, Sel, Bool),
            );
            builder.add_method::<AnyObject, _>(
                sel!(mouseDown:),
                html_switch_mouse_down as unsafe extern "C" fn(*mut AnyObject, Sel, *mut AnyObject),
            );
            builder.add_method::<AnyObject, _>(
                sel!(hitTest:),
                html_switch_hit_test
                    as unsafe extern "C" fn(*mut AnyObject, Sel, NSPoint) -> *mut AnyObject,
            );
            // become/resignFirstResponder return BOOL, not void.
            builder.add_method::<AnyObject, _>(
                sel!(becomeFirstResponder),
                html_switch_become_first_responder
                    as unsafe extern "C" fn(*mut AnyObject, Sel) -> Bool,
            );
            builder.add_method::<AnyObject, _>(
                sel!(resignFirstResponder),
                html_switch_resign_first_responder
                    as unsafe extern "C" fn(*mut AnyObject, Sel) -> Bool,
            );
        })
    })
}

pub(super) fn html_switch_class() -> *mut AnyObject {
    html_switch_class_handle().0 as *mut AnyObject
}

/// HTML reference switch implemented as a custom-drawn NSButton.
/// alloc +1; caller releases after adding to the parent view.
/// The right_x parameter is the control column's right edge; the switch aligns with the popup
/// field's trailing edge on the same settings column.
pub(super) unsafe fn make_switch(right_x: f64, y: f64, h: f64, checked: bool) -> *mut AnyObject {
    let switch_right_x = right_x - HTML_SWITCH_TRAILING_INSET;
    let sw: *mut AnyObject = msg_send![html_switch_class(), alloc];
    let sw: *mut AnyObject =
        msg_send![sw, initWithFrame: NSRect::new(NSPoint::new(right_x, y), NSSize::new(0.0, 0.0))];
    let _: () = msg_send![sw, setButtonType: 1isize]; // NSButtonTypePushOnPushOff
    let empty_title = make_nsstring("");
    let _: () = msg_send![sw, setTitle: empty_title];
    CFRelease(empty_title as *const c_void);
    // Custom-drawn control: give VoiceOver a role (design-style §11); the label is associated by
    // SettingsRow::register_label from the row's own label.
    let role = make_nsstring("AXCheckBox");
    let _: () = msg_send![sw, setAccessibilityRole: role];
    CFRelease(role as *const c_void);
    let _: () = msg_send![sw, setBordered: false];
    let _: () = msg_send![
        sw,
        setFrame: NSRect::new(
            NSPoint::new(
                switch_right_x - HTML_SWITCH_W,
                y + (h - HTML_SWITCH_H) / 2.0,
            ),
            NSSize::new(HTML_SWITCH_W, HTML_SWITCH_H)
        )
    ];
    let _: () = msg_send![sw, setWantsLayer: true];
    let layer: *mut AnyObject = msg_send![sw, layer];
    // The initial state is set BEFORE the first visual pass: the visual is then painted once at
    // its final position, with no off->on transition to replay.
    if checked {
        // Route through super so the state-changing override (`html_switch_set_state`) never sees
        // this call: a settings-content rebuild recreates every control, and going through the
        // overridden setter would start a knob spring on EVERY enabled switch the rebuild makes --
        // the "switches close and reopen" flicker the rebuild was reported for. The overridden
        // setter keeps the animated path for the user's own click (`html_switch_mouse_down`).
        type SetState = unsafe extern "C" fn(*mut ObjcSuper, Sel, isize);
        let mut sup = ObjcSuper::for_defined_class(sw as *mut c_void, html_switch_class_handle());
        let send: SetState = std::mem::transmute(objc_msgSendSuper as *const ());
        send(&mut sup, sel!(setState:), 1);
    }
    if !layer.is_null() {
        // `previous_state = None`: the paint has no transition to animate from, by construction.
        html_switch_apply_visual(sw, None);
    }
    sw
}

/// The tick count AppKit needs so that a stepped slider lands only on whole `step`s from `min` to
/// `max` inclusive. At least two, because one mark is not a range and AppKit treats a single-mark
/// slider as unstepped.
pub(super) fn stepped_slider_ticks(min: i64, max: i64, step: i64) -> i64 {
    let step = step.max(1);
    if max <= min {
        return 2;
    }
    ((max - min) / step + 1).max(2)
}

/// Identifier carried by sliders built by `make_stepped_slider`. The settings style-tree smoke
/// (`--smoke-settings-layout`) uses it to tell a deliberate stepped slider from a stray
/// tick-marked one, because the design system draws ticks only on a stepped slider.
pub(super) const STEPPED_SLIDER_IDENTIFIER: &str = "com.ohmytab.settings-stepped-slider";

/// A slider the user may only move between whole `step`s of its range.
///
/// AppKit performs the snapping itself (numberOfTickMarks: plus allowsTickMarkValuesOnly:), so the
/// knob can only rest on a step and the value the action commits is the value the control shows. A
/// continuous slider corrected afterwards cannot promise that: the cell re-applies the pointer
/// position during the tail of the event, so a write made from an action handler, a mouseUp:
/// override or a zero-delay timer was measured to be undone (the stored value said 50 while the
/// knob and the accessibility value stayed at 60.4).
///
/// Tick marks are drawn; they are also what makes the steps discoverable, which is the point.
#[allow(clippy::too_many_arguments)] // geometry + range + value + default exceeds the 7-arg limit.
pub(super) unsafe fn make_stepped_slider(
    x: f64,
    y: f64,
    w: f64,
    h: f64,
    min: i64,
    max: i64,
    step: i64,
    value: i64,
    default_value: Option<f64>,
) -> *mut AnyObject {
    let slider: *mut AnyObject = msg_send![settings_slider_class(), alloc];
    let slider: *mut AnyObject =
        msg_send![slider, initWithFrame: NSRect::new(NSPoint::new(x, y), NSSize::new(w, h))];
    let _: () = msg_send![slider, setContinuous: true];
    let _: () = msg_send![slider, setMinValue: min as f64];
    let _: () = msg_send![slider, setMaxValue: max as f64];
    let _: () =
        msg_send![slider, setNumberOfTickMarks: stepped_slider_ticks(min, max, step) as isize];
    let _: () = msg_send![slider, setAllowsTickMarkValuesOnly: true];
    let _: () = msg_send![slider, setIntegerValue: value];
    let identifier = make_nsstring(STEPPED_SLIDER_IDENTIFIER);
    let _: () = msg_send![slider, setIdentifier: identifier];
    CFRelease(identifier as *const c_void);
    apply_slider_default(slider, default_value);
    slider
}

/// A continuous-value slider (no tick snapping), for fractional ranges such as pointer
/// acceleration / tracking speed.
///
/// Unlike the integer slider this deliberately does NOT send actions continuously: every mouse
/// config change goes through apply_config_change → pointer::apply(), which rebuilds the event
/// system client and waits ~30ms for asynchronous matching. Firing that on every mouse-dragged
/// event would stall the whole drag, so the value applies once on release (or on a track click)
/// -- which is also the better moment for a hardware property.
#[allow(clippy::too_many_arguments)] // geometry + range + value + default exceeds the 7-arg limit.
pub(super) unsafe fn make_double_slider(
    x: f64,
    y: f64,
    w: f64,
    h: f64,
    min: f64,
    max: f64,
    value: f64,
    default_value: Option<f64>,
) -> *mut AnyObject {
    let slider: *mut AnyObject = msg_send![settings_slider_class(), alloc];
    let slider: *mut AnyObject =
        msg_send![slider, initWithFrame: NSRect::new(NSPoint::new(x, y), NSSize::new(w, h))];
    let _: () = msg_send![slider, setContinuous: false];
    let _: () = msg_send![slider, setMinValue: min];
    let _: () = msg_send![slider, setMaxValue: max];
    // No tick marks: NSSlider is continuous by default, and allowsTickMarkValuesOnly would
    // snap it to integers.
    let _: () = msg_send![slider, setDoubleValue: value];
    apply_slider_default(slider, default_value);
    slider
}

/// A dynamic NSSlider subclass: a double-click (clickCount == 2) restores the default registered
/// at creation and reuses the existing target/action chain (persisting the value and refreshing
/// the read-only readout both happen in handleControlChanged:).
///
/// The default lives in an ObjC ivar (`ohMyTabDefaultValue`, f64) so it follows the control's
/// lifetime -- no global pointer table, hence no cleanup coupling and no stale default if a
/// pointer is recycled. Sliders without a registered default behave exactly like a plain NSSlider.
static SETTINGS_SLIDER_CLS: OnceLock<StaticClass> = OnceLock::new();

/// The default-value ivar name (added at class registration); a has-flag ivar of the sibling name
/// distinguishes "registered a default" from "just a zeroed slot".
const SLIDER_DEFAULT_IVAR: &std::ffi::CStr = c"ohMyTabDefaultValue";
const SLIDER_HAS_DEFAULT_IVAR: &std::ffi::CStr = c"ohMyTabHasDefault";

/// The two ivars' byte offsets inside the instance (fixed after registration, resolved once).
/// Direct offset access instead of object_set/getInstanceVariable (see the note in ffi.rs).
static SLIDER_IVAR_OFFSETS: OnceLock<(isize, isize)> = OnceLock::new();

/// The slider class handle, so the `mouseDown:` override can dispatch super through the class
/// that defines it.
fn settings_slider_class_handle() -> StaticClass {
    StaticClass::register_once(&SETTINGS_SLIDER_CLS, c"OhMyTabSlider", || {
        let handle = build_class(c"OhMyTabSlider", class!(NSSlider), |builder| unsafe {
            // Ivars must be added before the class is registered, in this order: the offsets
            // resolved below read them as (has-default flag, default value) and are fixed at
            // registration. `f64` carries 8-byte alignment; the flag is Objective-C `char`.
            builder.add_ivar::<f64>(SLIDER_DEFAULT_IVAR);
            builder.add_ivar::<i8>(SLIDER_HAS_DEFAULT_IVAR);
            builder.add_method::<AnyObject, _>(
                sel!(mouseDown:),
                settings_slider_mouse_down
                    as unsafe extern "C" fn(*mut AnyObject, Sel, *mut AnyObject),
            );
        });
        // Resolve the offsets once, after registration (ivar_getOffset needs a registered class).
        let offsets = unsafe {
            let value_ivar =
                objc2::ffi::class_getInstanceVariable(handle.0, SLIDER_DEFAULT_IVAR.as_ptr());
            let flag_ivar =
                objc2::ffi::class_getInstanceVariable(handle.0, SLIDER_HAS_DEFAULT_IVAR.as_ptr());
            assert!(
                !value_ivar.is_null() && !flag_ivar.is_null(),
                "settings slider ivars must exist after registration"
            );
            (
                objc2::ffi::ivar_getOffset(flag_ivar),
                objc2::ffi::ivar_getOffset(value_ivar),
            )
        };
        let _ = SLIDER_IVAR_OFFSETS.set(offsets);
        handle
    })
}

fn settings_slider_class() -> *mut AnyObject {
    settings_slider_class_handle().0 as *mut AnyObject
}

/// Whether a double-click should restore the default (pure, for unit tests): we only take over
/// when it really is a double-click AND a default was registered.
fn slider_should_reset(click_count: isize, has_default: bool) -> bool {
    click_count == 2 && has_default
}

/// The default-value slot (instance base + offset); None before the class is initialized.
unsafe fn slider_default_slot(slider: *mut AnyObject) -> Option<(*mut u8, *mut f64)> {
    let (flag_offset, value_offset) = *SLIDER_IVAR_OFFSETS.get()?;
    let base = slider as *mut u8;
    Some((
        base.offset(flag_offset),
        base.offset(value_offset) as *mut f64,
    ))
}

/// Read the default registered on the control (None when absent).
unsafe fn slider_default_value(slider: *mut AnyObject) -> Option<f64> {
    let (flag, value) = slider_default_slot(slider)?;
    if *flag == 0 {
        None
    } else {
        Some(*value)
    }
}

/// Write the default into the control and attach a native tooltip describing the gesture
/// (a double-click is invisible, so it needs discoverability).
unsafe fn apply_slider_default(slider: *mut AnyObject, default_value: Option<f64>) {
    let Some(value) = default_value else {
        return;
    };
    if let Some((flag, slot)) = slider_default_slot(slider) {
        *slot = value;
        *flag = 1;
    }
    let text = tf(
        "settings.hint_double_click_default",
        &[("value", &settings_slider_display(value))],
    );
    let ns = make_nsstring(&text);
    let _: () = msg_send![slider, setToolTip: ns];
    CFRelease(ns as *const c_void);
}

/// Display text for the default: integral values without decimals (3), otherwise 2 decimals
/// (0.69) -- matching the readout's style.
fn settings_slider_display(value: f64) -> String {
    if (value.fract()).abs() < f64::EPSILON {
        format!("{}", value as i64)
    } else {
        format!("{value:.2}")
    }
}

/// The `mouseDown:` override -- a double-click restores the default; everything else goes back to
/// NSSlider (dragging / jump-to-click).
extern "C" fn settings_slider_mouse_down(this: *mut AnyObject, _cmd: Sel, event: *mut AnyObject) {
    crate::callback_guard::void("settings_slider_mouse_down", || unsafe {
        let slider = this;
        let click_count: isize = msg_send![event, clickCount];
        let default = slider_default_value(slider);
        if slider_should_reset(click_count, default.is_some()) {
            if let Some(value) = default {
                let _: () = msg_send![slider, setDoubleValue: value];
                // Reuse the existing action chain: apply_control_field persists the value and
                // on_control_changed refreshes the readout. Note the first click of the
                // double-click already took effect as a normal click (possibly one transient
                // write); this write is the final state. action/target are always bound in practice
                // (see bind_control); skip when either is null.
                let target: *mut AnyObject = msg_send![slider, target];
                // objc2 validates the declared return encoding (`action` returns a SEL whose code is
                // ':', so it cannot be read as `*const c_void`). A raw msgSend both tolerates nil
                // (an unbound slider) and skips that check.
                type ActionFn = unsafe extern "C" fn(*mut AnyObject, Sel) -> *const c_void;
                let read_action: ActionFn = std::mem::transmute(objc_msgSend as *const ());
                let action: *const c_void = read_action(slider, sel!(action));
                if !action.is_null() && !target.is_null() {
                    // objc2's Sel cannot represent a null selector, so the action is passed through
                    // as a raw pointer (the slot itself is a SEL).
                    type SendActionFn = unsafe extern "C" fn(
                        *mut AnyObject,
                        Sel,
                        *const c_void,
                        *mut AnyObject,
                        *mut AnyObject,
                    ) -> bool;
                    let app: *mut AnyObject = msg_send![class!(NSApplication), sharedApplication];
                    let f: SendActionFn = std::mem::transmute(objc_msgSend as *const ());
                    f(app, sel!(sendAction:to:from:), action, target, slider);
                }
            }
            // Do not call super: that would start another drag-tracking loop.
            return;
        }
        type MouseDownFn = unsafe extern "C" fn(*mut ObjcSuper, Sel, *mut AnyObject);
        let mut objc_super =
            ObjcSuper::for_defined_class(this as *mut c_void, settings_slider_class_handle());
        let f: MouseDownFn = std::mem::transmute(objc_msgSendSuper as *const ());
        f(&mut objc_super, sel!(mouseDown:), event);
    });
}

/// Apply a sidebar title's font/color and refresh the label's vertical optical alignment.
unsafe fn set_sidebar_title_appearance(
    btn: *mut AnyObject,
    title: &str,
    font: *mut AnyObject,
    color: *mut AnyObject,
) {
    let label = SIDEBAR_TITLE_LABELS
        .lock()
        .unwrap()
        .get(&(btn as usize))
        .map(|p| p.0)
        .unwrap_or(btn);
    set_sidebar_title_text(label, title, font, color);
    let button_frame: NSRect = msg_send![btn, frame];
    center_sidebar_label(label, button_frame.size.height);
}

/// Apply a sidebar label's font, colour, text and line height, leaving its geometry alone.
///
/// The colour is baked into the attributed string (`setTextColor:` is ignored once an attributed value
/// is set), so a colour-only change still has to rebuild that string -- but the colour cannot move a
/// glyph. Keeping the geometry out of this half is what keeps `center_sidebar_label` out of the hover
/// path: its ink measurement renders a bitmap and scans it, which made the sidebar hover visibly lag
/// behind the cursor.
unsafe fn set_sidebar_title_text(
    label: *mut AnyObject,
    title: &str,
    font: *mut AnyObject,
    color: *mut AnyObject,
) {
    if label.is_null() {
        return;
    }
    let title_ns = make_nsstring(title);
    let _: () = msg_send![label, setFont: font];
    let _: () = msg_send![label, setTextColor: color];
    let _: () = msg_send![label, setStringValue: title_ns];
    crate::ffi::set_text_field_line_height(
        label,
        crate::theme::line_height(
            crate::theme::FONT_CONTROL,
            crate::theme::LINE_HEIGHT_BODY_RATIO,
        ),
    );
    CFRelease(title_ns as *const c_void);
}

/// Set the sidebar button title as an attributed title, using the secondary text color when
/// unselected and the system accent color when selected.
pub(super) unsafe fn set_sidebar_title(btn: *mut AnyObject, title: &str, selected: bool) {
    let font: *mut AnyObject = msg_send![class!(NSFont), systemFontOfSize: crate::theme::FONT_CONTROL, weight: crate::theme::FONT_WEIGHT_REGULAR];
    let color = settings_text_color(if selected {
        SettingsTextRole::NavActive
    } else {
        SettingsTextRole::Sidebar
    });
    set_sidebar_title_appearance(btn, title, font, color);
    if let Some(icon) = SIDEBAR_ICON_VIEWS
        .lock()
        .unwrap()
        .get(&(btn as usize))
        .map(|p| p.0)
    {
        let _: () = msg_send![icon, setContentTintColor: color];
    }
    let _: () = msg_send![btn, setContentTintColor: color];
}

/// Apply the sidebar hover fill and foreground. The selected item owns its separate highlight.
unsafe fn set_sidebar_hovered(btn: *mut AnyObject, hovered: bool) {
    if btn.is_null() {
        return;
    }
    let tag: isize = msg_send![btn, tag];
    let selected = tag >= 0 && tag as usize == SIDEBAR_SELECTED.load(Ordering::SeqCst);
    let hovered = hovered && !selected;
    let palette = settings_palette();
    let layer: *mut AnyObject = msg_send![btn, layer];
    if !layer.is_null() {
        let fill = if hovered {
            sidebar_hover_fill(palette)
        } else {
            0x00000000
        };
        layer_set_background(layer, crate::ffi::hex_to_cg_color(fill));
    }
    let color = settings_text_color(if selected {
        SettingsTextRole::NavActive
    } else if hovered {
        SettingsTextRole::Primary
    } else {
        SettingsTextRole::Sidebar
    });
    let label = SIDEBAR_TITLE_LABELS
        .lock()
        .unwrap()
        .get(&(btn as usize))
        .map(|p| p.0);
    if let Some(label) = label {
        // Colour only: the title, font and row height are unchanged, so the frame this label was
        // already given still holds the ink on the row's mid-line. Re-centring here would re-run the
        // bitmap measurement on every hover change.
        let title = crate::ffi::nsstring_to_rust(msg_send![label, stringValue]);
        let font: *mut AnyObject = msg_send![label, font];
        set_sidebar_title_text(label, &title, font, color);
    }
    if let Some(icon) = SIDEBAR_ICON_VIEWS
        .lock()
        .unwrap()
        .get(&(btn as usize))
        .map(|p| p.0)
    {
        let _: () = msg_send![icon, setContentTintColor: color];
    }
    let _: () = msg_send![btn, setContentTintColor: color];
}

/// Whether a styled action button re-establishes its tracking area from its live bounds.
///
/// Regression: the area was installed ONCE at construction over the creation frame, and the
/// renderer places the button afterwards -- so the area described the wrong rectangle and the
/// hover fill could stick after the pointer left. A button that overrides `updateTrackingAreas`
/// always ends up with exactly one area, matching its current bounds.
pub(super) unsafe fn action_button_tracking_area_smoke(button: *mut AnyObject) -> bool {
    if button.is_null() {
        return false;
    }
    const MOUSE_ENTERED_AND_EXITED: u64 = 0x01;
    const IN_VISIBLE_RECT: u64 = 0x200;
    let areas: *mut AnyObject = msg_send![button, trackingAreas];
    if areas.is_null() {
        return false;
    }
    let count: usize = msg_send![areas, count];
    if count != 1 {
        return false;
    }
    let area: *mut AnyObject = msg_send![areas, objectAtIndex: 0usize];
    if area.is_null() {
        return false;
    }
    let options: u64 = msg_send![area, options];
    let owner: *mut AnyObject = msg_send![area, owner];
    options & MOUSE_ENTERED_AND_EXITED != 0
        && options & IN_VISIBLE_RECT != 0
        && owner == button
        && msg_send![button, respondsToSelector: sel!(updateTrackingAreas)]
}

pub(super) unsafe fn sidebar_hover_style_smoke(button: *mut AnyObject) -> bool {
    if button.is_null() {
        return false;
    }
    let tag: isize = msg_send![button, tag];
    if tag >= 0 && tag as usize == SIDEBAR_SELECTED.load(Ordering::SeqCst) {
        return false;
    }
    let layer: *mut AnyObject = msg_send![button, layer];
    if layer.is_null() {
        return false;
    }
    // A hover change alters colour only, so it must not re-measure the label's ink: that measurement
    // renders the button into a bitmap and scans it, which is the difference between a hover that
    // tracks the cursor and one that visibly lags it.
    let before_hover = SIDEBAR_INK_MEASUREMENTS.load(Ordering::SeqCst);
    set_sidebar_hovered(button, true);
    let fill = crate::ffi::layer_background_color(layer);
    let observed_alpha = if fill.is_null() {
        0.0
    } else {
        crate::ffi::CGColorGetAlpha(fill)
    };
    let expected_alpha = f64::from(sidebar_hover_fill(settings_palette()) & 0xFF) / 255.0;
    set_sidebar_hovered(button, false);
    let cleared: *mut c_void = crate::ffi::layer_background_color(layer);
    let cleared_alpha = if cleared.is_null() {
        1.0
    } else {
        crate::ffi::CGColorGetAlpha(cleared)
    };
    let measurements = SIDEBAR_INK_MEASUREMENTS.load(Ordering::SeqCst);
    if measurements != before_hover {
        log_info!(
            "[smoke-settings-layout] a hover change re-measured the sidebar ink {} time(s); hover must not run the bitmap measurement",
            measurements - before_hover
        );
        return false;
    }
    (observed_alpha - expected_alpha).abs() <= 0.005 && cleared_alpha <= 0.005
}

/// The vertical span of a child view's ink, measured by rendering its PARENT and scanning only the
/// child's columns: the view's own rendered position, in the parent's coordinate space (y-up).
///
/// Rendering the child alone is not equivalent. A label rendered by itself reports its ink at a
/// position the window does not honour -- the two differ in the direction of the parent's flippedness
/// -- so a correction and an assertion that both used the solo measurement agreed with each other
/// while the screen disagreed with both.
///
/// The background is sampled at the parent's left edge, mid-height: that point is inside the rounded
/// rect (so it never falls in a clipped corner, which would report the wash as ink) and outside the
/// child's own columns.
/// Convert a bitmap row range into a span in the parent view's own coordinate space.
///
/// `top`/`bottom` are pixel *row indices* (bottom >= top), and a row covers `[i, i+1)`, so its centre
/// is `i + 0.5`. A flipped parent -- the sidebar buttons are flipped -- grows y downward, so its row
/// order already matches its coordinates; a parent that is not flipped needs the rows mirrored about
/// the bitmap. Treating a flipped parent as y-up mirrors the span, which is a real defect this
/// repository shipped: the text is drawn visibly off the row's mid-line, and because the correction and
/// the assertion shared the same measurement they agreed with each other while the screen disagreed
/// with both. The conversion is a pure function so that mistake has an assertion of its own.
pub(super) fn pixel_rows_to_parent_span(
    top: isize,
    bottom: isize,
    pixels_high: isize,
    scale_y: f64,
    parent_origin_y: f64,
    flipped: bool,
) -> (f64, f64) {
    let (a, b) = if flipped {
        (top as f64 + 0.5, bottom as f64 + 0.5)
    } else {
        (
            pixels_high as f64 - (bottom as f64 + 0.5),
            pixels_high as f64 - (top as f64 + 0.5),
        )
    };
    (parent_origin_y + a / scale_y, parent_origin_y + b / scale_y)
}

pub(super) unsafe fn child_ink_span_in_parent(child: *mut AnyObject) -> Option<(f64, f64)> {
    if child.is_null() {
        return None;
    }
    let parent: *mut AnyObject = msg_send![child, superview];
    if parent.is_null() {
        return None;
    }
    let pb: NSRect = msg_send![parent, bounds];
    if pb.size.width <= 1.0 || pb.size.height <= 1.0 {
        return None;
    }
    let rep: *mut AnyObject = msg_send![parent, bitmapImageRepForCachingDisplayInRect: pb];
    if rep.is_null() {
        return None;
    }
    let _: () = msg_send![parent, cacheDisplayInRect: pb, toBitmapImageRep: rep];
    let pw: isize = msg_send![rep, pixelsWide];
    let ph: isize = msg_send![rep, pixelsHigh];
    if pw <= 1 || ph <= 1 {
        return None;
    }
    let sx = pw as f64 / pb.size.width;
    let sy = ph as f64 / pb.size.height;
    let cf: NSRect = msg_send![child, frame];
    let x0 = ((cf.origin.x - pb.origin.x) * sx).floor().max(0.0) as isize;
    let x1 = (((cf.origin.x - pb.origin.x) + cf.size.width) * sx)
        .ceil()
        .min(pw as f64) as isize;
    if x1 <= x0 {
        return None;
    }
    // Scan the bitmap's own bytes: `colorAtX:y:` allocates an NSColor per pixel through an ObjC
    // message, and this loop runs over ~20k pixels per label per rebuild -- that per-pixel cost is
    // what made a locale switch visibly stall the main thread. Comparing raw channel bytes at the
    // same positions is equivalent: the background is uniform, so "any channel differs" means ink
    // regardless of byte order or premultiplication. 5/255 matches the old 0.02 threshold.
    let data: *mut u8 = msg_send![rep, bitmapData];
    let bytes_per_row: isize = msg_send![rep, bytesPerRow];
    let samples: isize = msg_send![rep, samplesPerPixel];
    // Only scan a format we can index safely: packed 8-bit samples, one plane. Anything else
    // (planar, float, 16-bit) makes `px * samples` address the wrong bytes -- return unmeasurable
    // instead of reading garbage.
    let bits_per_sample: isize = msg_send![rep, bitsPerSample];
    let bits_per_pixel: isize = msg_send![rep, bitsPerPixel];
    let planar: bool = msg_send![rep, isPlanar];
    let usable = bits_per_sample == 8
        && bits_per_pixel == samples * 8
        && !planar
        && bytes_per_row >= pw * samples;
    if data.is_null() || samples < 3 || !usable {
        return None;
    }
    let n = samples as usize;
    let bg_offset = (ph / 2) as usize * bytes_per_row as usize;
    let mut top = isize::MAX;
    let mut bottom = isize::MIN;
    for py in 0..ph {
        let row = unsafe {
            std::slice::from_raw_parts(
                data.add(py as usize * bytes_per_row as usize),
                pw as usize * n,
            )
        };
        let bg = unsafe { std::slice::from_raw_parts(data.add(bg_offset), n) };
        for px in x0..x1 {
            let px_offset = px as usize * n;
            let differs = (0..n).any(|ch| (row[px_offset + ch] as i32 - bg[ch] as i32).abs() > 5);
            if differs {
                top = top.min(py);
                bottom = bottom.max(py);
            }
        }
    }
    if top > bottom {
        return None;
    }
    let flipped: bool = msg_send![parent, isFlipped];
    Some(pixel_rows_to_parent_span(
        top,
        bottom,
        ph,
        sy,
        pb.origin.y,
        flipped,
    ))
}

/// Ink span of one view, measured inside its OWN box.
///
/// `child_ink_span_in_parent` renders the whole parent and takes its background from the parent
/// vertical midpoint. That is fine for a sidebar button, whose parent is a uniform row, but a
/// section heading lives on the page document, whose midpoint lands on a card: the sampled
/// background would be the card surface rather than the page, and the card edge below the heading
/// would read as ink. This scan is limited to the heading box own frame and takes its background
/// from that frame own top edge, so nothing outside the box can enter the result.
///
/// Returns the span in the parent coordinate space, as `child_ink_span_in_parent` does.
pub(super) unsafe fn view_ink_span_in_own_box(child: *mut AnyObject) -> Option<(f64, f64)> {
    if child.is_null() {
        return None;
    }
    let parent: *mut AnyObject = msg_send![child, superview];
    if parent.is_null() {
        return None;
    }
    let pb: NSRect = msg_send![parent, bounds];
    if pb.size.width <= 1.0 || pb.size.height <= 1.0 {
        return None;
    }
    let cf: NSRect = msg_send![child, frame];
    if cf.size.width <= 1.0 || cf.size.height <= 1.0 {
        return None;
    }
    // Only the child box is rendered and scanned; nothing below it in the parent (a card, a rule,
    // another heading) is part of the bitmap at all.
    let mut scan = cf;
    scan.origin.x = (scan.origin.x - pb.origin.x).max(0.0);
    scan.origin.y = (scan.origin.y - pb.origin.y).max(0.0);
    let rep: *mut AnyObject = msg_send![parent, bitmapImageRepForCachingDisplayInRect: scan];
    if rep.is_null() {
        return None;
    }
    let _: () = msg_send![parent, cacheDisplayInRect: scan, toBitmapImageRep: rep];
    let pw: isize = msg_send![rep, pixelsWide];
    let ph: isize = msg_send![rep, pixelsHigh];
    if pw <= 2 || ph <= 2 {
        return None;
    }
    let data: *mut u8 = msg_send![rep, bitmapData];
    let bytes_per_row: isize = msg_send![rep, bytesPerRow];
    let samples: isize = msg_send![rep, samplesPerPixel];
    let bits_per_sample: isize = msg_send![rep, bitsPerSample];
    let bits_per_pixel: isize = msg_send![rep, bitsPerPixel];
    let planar: bool = msg_send![rep, isPlanar];
    let usable = bits_per_sample == 8
        && bits_per_pixel == samples * 8
        && !planar
        && bytes_per_row >= pw * samples;
    if data.is_null() || samples < 3 || !usable {
        return None;
    }
    let n = samples as usize;
    // Background from the top-left pixel of the box: a heading box opens above its cap height, so it
    // is page surface there. Read as raw bytes, which is equivalent to comparing colours because the
    // scan compares the same positions against the same reference.
    let top_row = std::slice::from_raw_parts(data, pw as usize * n);
    let mut bg = [0u8; 4];
    bg[..n].copy_from_slice(&top_row[..n]);
    let mut ink_top = isize::MAX;
    let mut ink_bottom = isize::MIN;
    for py in 0..ph {
        let row = std::slice::from_raw_parts(
            data.add(py as usize * bytes_per_row as usize),
            pw as usize * n,
        );
        for px in 0..pw {
            let off = px as usize * n;
            if (0..n).any(|ch| (row[off + ch] as i32 - bg[ch] as i32).abs() > 5) {
                ink_top = ink_top.min(py);
                ink_bottom = ink_bottom.max(py);
            }
        }
    }
    if ink_top > ink_bottom {
        return None;
    }
    let flipped: bool = msg_send![parent, isFlipped];
    let scale_y = ph as f64 / scan.size.height;
    Some(pixel_rows_to_parent_span(
        ink_top,
        ink_bottom,
        ph,
        scale_y,
        scan.origin.y + pb.origin.y,
        flipped,
    ))
}

/// A label's current title, for a diagnostic that has to name the row it is about. Never fails: an
/// unreadable or empty title becomes a placeholder rather than aborting the check that uses it.
unsafe fn sidebar_label_title(label: *mut AnyObject) -> String {
    let value: *mut AnyObject = msg_send![label, stringValue];
    if value.is_null() {
        return String::from("<unreadable>");
    }
    let cstr: *const std::os::raw::c_char = msg_send![value, UTF8String];
    if cstr.is_null() {
        return String::from("<unreadable>");
    }
    std::ffi::CStr::from_ptr(cstr)
        .to_string_lossy()
        .into_owned()
}

/// A sidebar button's current title, for diagnostics. The title lives on a registered label
/// subview, not on the button itself, so reading the button's `title` would compare against the
/// wrong object (it is empty).
pub(super) unsafe fn sidebar_button_title(btn: *mut AnyObject) -> String {
    if btn.is_null() {
        return String::from("<unreadable>");
    }
    let label = SIDEBAR_TITLE_LABELS
        .lock()
        .unwrap()
        .get(&(btn as usize))
        .map(|pointer| pointer.0)
        .unwrap_or(btn);
    sidebar_label_title(label)
}

/// Assert the sidebar's icon and title ink share one vertical mid-line on the real view tree.
///
/// This is the A1 assertion for the misalignment defect: the label's frame was centred while its ink
/// was not, so the icon read as sitting high beside its title. It is measured from each view's own
/// rendered pixels rather than from the frames, because the frames are exactly what was wrong. The
/// tolerance is 1pt: one display pixel at 1x, and below the ~1.6pt error the defect produced.
pub(super) unsafe fn debug_validate_sidebar_ink_alignment() -> bool {
    // Every sidebar button registers both a label and an icon, so a label without one is itself an
    // anomaly. It must fail rather than be filtered out: a dropped pair is a row this check silently
    // stopped covering, which is the same "cannot decide reads as pass" hole as a failed measurement.
    let mut rows: Vec<(*mut AnyObject, *mut AnyObject)> = Vec::new();
    let mut unpaired = 0usize;
    {
        let labels = SIDEBAR_TITLE_LABELS.lock().unwrap();
        let icons = SIDEBAR_ICON_VIEWS.lock().unwrap();
        for (button, label) in labels.iter() {
            match icons.get(button) {
                Some(icon) => rows.push((label.0, icon.0)),
                None => unpaired += 1,
            }
        }
    }
    if unpaired > 0 {
        log_info!(
            "[smoke-settings-layout] {unpaired} sidebar row(s) have a title but no icon, so alignment cannot be decided"
        );
        return false;
    }
    if rows.is_empty() {
        log_info!("[smoke-settings-layout] no sidebar label/icon pair is registered to measure");
        return false;
    }
    let mut checked = 0;
    for (label, icon) in rows {
        // Each view's ink is measured in its own space and then placed in the row through its own
        // frame: both frames are subviews of the same button, so their origins are comparable.
        // A row that cannot be measured is a failure, not a skip: the label falls back to plain
        // box-centring when the measurement cannot read it, so skipping would let the very regression
        // this asserts away report a pass. "Cannot decide" must never read as "aligned".
        //
        // Parent-rendered on purpose. A label rendered *by itself* reports an ink position the window
        // does not honour -- it sits too high on the real settings window -- so a correction and
        // an assertion that both used the solo render would agree with each other while the screen
        // disagreed with both. That is exactly the self-confirming loop this replaced.
        let (Some((icon_lo, icon_hi)), Some((label_lo, label_hi))) = (
            child_ink_span_in_parent(icon),
            child_ink_span_in_parent(label),
        ) else {
            log_info!(
                "[smoke-settings-layout] sidebar ink is not measurable for one row, so alignment cannot be decided (label {:?})",
                sidebar_label_title(label)
            );
            return false;
        };
        // Both spans are already measured in the button's space, which is the space the row's
        // children are laid out in, so their mid-points are directly comparable.
        let icon_mid = (icon_lo + icon_hi) / 2.0;
        let label_mid = (label_lo + label_hi) / 2.0;
        let delta = (label_mid - icon_mid).abs();
        if delta > 1.0 {
            log_info!(
                "[smoke-settings-layout] sidebar ink misaligned for {:?}: icon mid {icon_mid:.2} (ink {icon_lo:.2}..{icon_hi:.2}), label mid {label_mid:.2} (ink {label_lo:.2}..{label_hi:.2}), delta {delta:.2}pt",
                sidebar_label_title(label)
            );
            return false;
        }
        checked += 1;
    }
    if checked == 0 {
        log_info!("[smoke-settings-layout] no sidebar row produced measurable ink");
        return false;
    }
    log_info!(
        "[smoke-settings-layout] sidebar icon and title ink share one mid-line ({checked} rows)"
    );
    true
}

/// Frame the sidebar label so its *inked* glyphs centre on the same line as the icon beside them.
///
/// Centring the label's frame is not enough, and no constant closes the gap: `cellSizeForBounds`
/// returns the paragraph line box, whose height the style sets independently of the font
/// (`theme::line_height(FONT_CONTROL, LINE_HEIGHT_BODY_RATIO)` = 19.6pt against a 16.49pt natural
/// line), and AppKit pins the *baseline* near the box bottom, so every extra point of line height is
/// empty space above the glyphs. Centring that box therefore draws the ink low -- measured on the real
/// control low, and the error is content-dependent -- larger once a title has a descender such as `g`
/// or `p` -- so a fixed compensation would misalign whole locales: exactly the class of bug this
/// replaces.
///
/// The ink position is therefore measured from the rendered control, not derived.
/// `child_ink_span_in_parent` renders the button and returns the label's ink inside it, which is the
/// position the window actually draws; centring that mid-line on the row is then arithmetic. The rule
/// is the same for a one-line and a wrapped title -- it centres whatever was drawn -- and it falls
/// back to the plain box-centred position when the measurement is unavailable, which is the previous
/// behaviour rather than a wrong guess.
unsafe fn center_sidebar_label(label: *mut AnyObject, row_h: f64) {
    if label.is_null() {
        return;
    }
    let cell: *mut AnyObject = msg_send![label, cell];
    if cell.is_null() {
        return;
    }
    let bounds: NSRect = msg_send![label, bounds];
    // The cache key is computed before anything is measured. A colour-only caller (page switch, hover)
    // passes the same title, font and row height as last time, so the resolved frame below is still
    // correct and the bitmap measurement can be skipped entirely.
    let title = sidebar_label_title(label);
    let font: *mut AnyObject = msg_send![label, font];
    let font_size: f64 = if font.is_null() {
        0.0
    } else {
        msg_send![font, pointSize]
    };
    // The result is read off a bitmap, so it depends on the backing store. A label with no window yet
    // reports no scale; that case still resolves correctly (verified: the frame it produces is where
    // the attached, displayed window draws the ink), and it is keyed apart from any attached pass so
    // the two can never be confused for each other.
    let window: *mut AnyObject = msg_send![label, window];
    let backing_scale: f64 = if window.is_null() {
        0.0
    } else {
        msg_send![window, backingScaleFactor]
    };
    let key = SidebarLabelGeometry {
        row_h,
        width: bounds.size.width,
        title,
        font_size,
        backing_scale,
    };
    let cached = SIDEBAR_LABEL_GEOMETRY
        .lock()
        .unwrap()
        .get(&(label as usize))
        .filter(|c| c.key == key)
        .map(|c| (c.origin_y, c.height));
    if let Some((origin_y, height)) = cached {
        let mut frame: NSRect = msg_send![label, frame];
        frame.origin.y = origin_y;
        frame.size.height = height;
        let _: () = msg_send![label, setFrame: frame];
        return;
    }
    let bounds = NSRect::new(
        bounds.origin,
        NSSize::new(bounds.size.width, row_h.max(1.0)),
    );
    let measured: NSSize = msg_send![cell, cellSizeForBounds: bounds];
    if !measured.height.is_finite() || measured.height <= 0.0 {
        return;
    }
    let mut frame: NSRect = msg_send![label, frame];
    frame.origin.y = sidebar_label_frame_y(row_h, measured.height);
    frame.size.height = measured.height;
    let _: () = msg_send![label, setFrame: frame];
    // A label with no window cannot be measured against its real backing scale, and the answer is
    // always thrown away by the post-attach pass (`select_sidebar` re-titles every row once the
    // window exists, so `backing_scale` changes and the cache key misses). Box-centre and stop.
    let window: *mut AnyObject = msg_send![label, window];
    if window.is_null() {
        return;
    }
    // The ink is only measurable with the frame settled, so the correction is a second pass: measure
    // what this frame actually draws, then move the frame by the difference. The measurement renders
    // the *button* and scans the label's columns, because the position a label reports when rendered
    // alone is not the position the window draws it at; correcting against the
    // solo render would move the text to a place the screen never agrees with. The returned span is
    // in the button's space, so the label's own frame origin is already included in it.
    SIDEBAR_INK_MEASUREMENTS.fetch_add(1, Ordering::SeqCst);
    if let Some((ink_lo, ink_hi)) = child_ink_span_in_parent(label) {
        let ink_mid = (ink_lo + ink_hi) / 2.0;
        let shift = row_h / 2.0 - ink_mid;
        if shift.is_finite() && shift.abs() > 0.01 {
            // Keep the label inside its row: a shift larger than the ink's own room would be a
            // measurement artefact, not a correction.
            let room = (row_h - frame.size.height).max(0.0) / 2.0;
            let clamped = shift.clamp(-room - 1.0, room + 1.0);
            frame.origin.y += clamped;
            let _: () = msg_send![label, setFrame: frame];
        }
    } else {
        // Not measurable: leave the frame box-centred and do not cache it, so a later call with the
        // same inputs tries again instead of pinning a position that was never verified.
        return;
    }
    SIDEBAR_LABEL_GEOMETRY.lock().unwrap().insert(
        label as usize,
        ResolvedSidebarLabel {
            key,
            origin_y: frame.origin.y,
            height: frame.size.height,
        },
    );
}

/// Frame origin for a label of `frame_h` inside a `row_h` row, before the ink correction: the box
/// centred in the row, never above it.
fn sidebar_label_frame_y(row_h: f64, frame_h: f64) -> f64 {
    if !row_h.is_finite() || !frame_h.is_finite() || frame_h <= 0.0 {
        return 0.0;
    }
    (row_h - frame_h).max(0.0) / 2.0
}

/// Show or hide the small update marker attached to a sidebar button's icon.
pub(super) unsafe fn set_sidebar_update_indicator(btn: *mut AnyObject, visible: bool) {
    if btn.is_null() {
        return;
    }

    let key = btn as usize;
    if let Some(dot) = SIDEBAR_UPDATE_DOTS.lock().unwrap().get(&key).map(|p| p.0) {
        let _: () = msg_send![dot, setHidden: !visible];
        return;
    }
    if !visible {
        return;
    }

    let icon_view = SIDEBAR_ICON_VIEWS
        .lock()
        .unwrap()
        .get(&key)
        .map(|p| p.0)
        .unwrap_or(std::ptr::null_mut());
    let dot_size = 6.0;
    // Use a sublayer instead of a subview so the marker stays purely visual and never steals
    // clicks from the sidebar button beneath it.
    let dot: *mut AnyObject = msg_send![class!(CALayer), layer];
    let (dot_parent, dot_frame) = if !icon_view.is_null() {
        let _: () = msg_send![icon_view, setWantsLayer: true];
        let icon_layer: *mut AnyObject = msg_send![icon_view, layer];
        let bounds: NSRect = msg_send![icon_view, bounds];
        (
            icon_layer,
            NSRect::new(
                // The icon's backing layer uses a bottom-up y axis; the larger y places the dot
                // at the icon's visual top edge rather than beside its vertical center.
                NSPoint::new(
                    bounds.size.width - dot_size * 0.7,
                    bounds.size.height - dot_size * 0.7,
                ),
                NSSize::new(dot_size, dot_size),
            ),
        )
    } else {
        let bounds: NSRect = msg_send![btn, bounds];
        (
            msg_send![btn, layer],
            NSRect::new(
                NSPoint::new(
                    bounds.size.width - dot_size * 2.0,
                    bounds.size.height - dot_size * 2.0,
                ),
                NSSize::new(dot_size, dot_size),
            ),
        )
    };
    if dot_parent.is_null() {
        return;
    }
    let _: () = msg_send![dot, setFrame: dot_frame];
    // CALayer does not clamp a too-large corner radius: RADIUS_FULL renders an unrounded square.
    // The status dot must stay circular, so cap the radius at half its bounds.
    let _: () = msg_send![dot, setCornerRadius: crate::theme::rounded_inset_radius(
        crate::theme::RADIUS_FULL,
        dot_size,
        dot_size,
    )];
    layer_set_background(
        dot,
        crate::ffi::hex_to_cg_color(settings_palette().destructive),
    );
    let _: () = msg_send![dot_parent, addSublayer: dot];
    SIDEBAR_UPDATE_DOTS
        .lock()
        .unwrap()
        .insert(key, ObjPtr::new(dot));
}

fn sidebar_hover_fill(palette: crate::theme::UiPalette) -> u32 {
    palette.hover_bg
}

/// Sidebar button (borderless NSButton; left-aligned icon + title; tag selects the page).
/// The component layer supplies the child frames so every item shares one alignment contract.
#[allow(clippy::too_many_arguments)]
pub(super) unsafe fn make_sidebar_button(
    parent: *mut AnyObject,
    target: *mut AnyObject,
    title: &str,
    symbol: &str,
    tag: isize,
    x: f64,
    y: f64,
    w: f64,
    row_h: f64,
    icon_frame: NSRect,
    label_frame: NSRect,
) -> *mut AnyObject {
    let h = row_h;
    let btn: *mut AnyObject = msg_send![sidebar_button_class(), alloc];
    let btn: *mut AnyObject =
        msg_send![btn, initWithFrame: NSRect::new(NSPoint::new(x, y), NSSize::new(w, h))];
    let _: () = msg_send![btn, setButtonType: 0isize]; // NSPushInPushButton
    let _: () = msg_send![btn, setBordered: false];
    // NSButton starts with the default title "Button".  The sidebar title is rendered by
    // the fixed-column NSTextField below, so clear the native title to avoid drawing it twice.
    let empty_title = make_nsstring("");
    let _: () = msg_send![btn, setTitle: empty_title];
    CFRelease(empty_title as *const c_void);
    let _: () = msg_send![btn, setAlignment: 0isize]; // NSTextAlignmentLeft
    let _: () = msg_send![btn, setWantsLayer: true];
    let btn_layer: *mut AnyObject = msg_send![btn, layer];
    if !btn_layer.is_null() {
        layer_set_background(btn_layer, crate::ffi::hex_to_cg_color(0x00000000u32));
        let _: () = msg_send![btn_layer, setCornerRadius: crate::theme::RADIUS_CONTROL];
        let _: () = msg_send![btn_layer, setMasksToBounds: true];
    }
    let _: () = msg_send![btn, setTag: tag];
    let symbol_ns = make_nsstring(symbol);
    let image: *mut AnyObject = msg_send![
        class!(NSImage),
        imageWithSystemSymbolName: symbol_ns,
        accessibilityDescription: std::ptr::null::<AnyObject>()
    ];
    CFRelease(symbol_ns as *const c_void);
    if !image.is_null() {
        let icon_view: *mut AnyObject = msg_send![class!(NSImageView), alloc];
        let icon_view: *mut AnyObject = msg_send![
            icon_view,
            initWithFrame: icon_frame
        ];
        let _: () = msg_send![icon_view, setImage: image];
        let _: () = msg_send![icon_view, setImageScaling: 3isize];
        let _: () = msg_send![icon_view, setEditable: false];
        let _: () = msg_send![icon_view, setWantsLayer: false];
        let _: () = msg_send![btn, addSubview: icon_view];
        SIDEBAR_ICON_VIEWS
            .lock()
            .unwrap()
            .insert(btn as usize, ObjPtr::new(icon_view));
        release_obj(icon_view);
    }
    let label: *mut AnyObject = msg_send![class!(NSTextField), alloc];
    let label: *mut AnyObject = msg_send![
        label,
        initWithFrame: label_frame
    ];
    let _: () = msg_send![label, setBezeled: false];
    let _: () = msg_send![label, setDrawsBackground: false];
    let _: () = msg_send![label, setEditable: false];
    let label_color = settings_text_color(SettingsTextRole::Sidebar);
    let _: () = msg_send![label, setTextColor: label_color];
    let _: () = msg_send![label, setSelectable: false];
    let _: () = msg_send![label, setAlignment: -1isize]; // NSTextAlignmentNatural
                                                         // Keep every sidebar row at the same measured height, while allowing its label to use at
                                                         // most two lines. Longer localized titles are truncated only after the shared row is full.
    let _: () = msg_send![label, setUsesSingleLineMode: false];
    let _: () = msg_send![label, setLineBreakMode: 0isize]; // NSLineBreakByWordWrapping
    if msg_send![label, respondsToSelector: sel!(setMaximumNumberOfLines:)] {
        let _: () = msg_send![label, setMaximumNumberOfLines: 2isize];
    }
    if msg_send![label, respondsToSelector: sel!(setTruncatesLastVisibleLine:)] {
        let _: () = msg_send![label, setTruncatesLastVisibleLine: true];
    }
    let _: () = msg_send![label, setPreferredMaxLayoutWidth: label_frame.size.width];
    let _: () = msg_send![label, setEnabled: false];
    let _: () = msg_send![btn, addSubview: label];
    SIDEBAR_TITLE_LABELS
        .lock()
        .unwrap()
        .insert(btn as usize, ObjPtr::new(label));
    release_obj(label);
    let tracking: *mut AnyObject = msg_send![class!(NSTrackingArea), alloc];
    let tracking: *mut AnyObject = msg_send![
        tracking,
        initWithRect: NSRect::new(NSPoint::new(0.0, 0.0), NSSize::new(w, h)),
        options: 0x01u64 | 0x80u64 | 0x200u64,
        owner: btn,
        userInfo: std::ptr::null::<AnyObject>()
    ];
    let _: () = msg_send![btn, addTrackingArea: tracking];
    release_obj(tracking);
    set_sidebar_title(btn, title, false);
    // adaptive: top- and left-anchored, fixed size
    let _: () = msg_send![btn, setAutoresizingMask: 12u64];
    let _: () = msg_send![btn, setTarget: target];
    let _: () = msg_send![btn, setAction: sel!(handleSettingsSidebar:)];
    let _: () = msg_send![parent, addSubview: btn];
    release_obj(btn);
    btn
}

/// Height of the label box a section heading is drawn in: `add_header` places the box's bottom
/// edge at the caller's y and grows upwards by this much. The page-top rhythm needs the height to
/// convert cursors, so it is exported here instead of being written out again elsewhere. The
/// mock's `.section-title` box measures 14.99pt; 15 keeps it on our 4-point grid.
pub(super) const SECTION_HEADER_H: f64 = 15.0;

/// How far a section heading's text sits inside the card's left edge: the mock's
/// `.section-title { margin-left: 4px }`. Applied inside `add_header` so every heading --
/// sections and the search results' -- carries the same inset.
pub(super) const SECTION_HEADER_X_INSET: f64 = 4.0;

/// Section header label: the style document's `section-header` role (12pt semibold, secondary,
/// no extra tracking); released after being added to the parent.
pub(super) unsafe fn add_header(
    parent: *mut AnyObject,
    text: &str,
    x: f64,
    y: f64,
    w: f64,
) -> *mut AnyObject {
    let label: *mut AnyObject = msg_send![class!(NSTextField), alloc];
    let label: *mut AnyObject = msg_send![
        label,
        initWithFrame: NSRect::new(
            NSPoint::new(x + SECTION_HEADER_X_INSET, y),
            NSSize::new((w - SECTION_HEADER_X_INSET).max(1.0), SECTION_HEADER_H)
        )
    ];
    // Keep localized wording intact: uppercase is a hierarchy channel English has but CJK does
    // not. Weight, color, and spacing carry the section level instead.
    let ns = make_nsstring(text);
    let _: () = msg_send![label, setStringValue: ns];
    CFRelease(ns as *const c_void);
    let _: () = msg_send![label, setBezeled: false];
    let _: () = msg_send![label, setDrawsBackground: false];
    let _: () = msg_send![label, setEditable: false];
    let font: *mut AnyObject = msg_send![
        class!(NSFont),
        systemFontOfSize: crate::theme::FONT_SECTION_TITLE,
        weight: crate::theme::FONT_WEIGHT_SEMIBOLD
    ];
    let _: () = msg_send![label, setFont: font];
    apply_settings_text_role(label, SettingsTextRole::Secondary);
    // Adaptive: stretch width with the parent, stay top-anchored (MinYMargin).
    // Vertical placement belongs to the page layout owner (no MinYMargin).
    let _: () = msg_send![label, setAutoresizingMask: 2u64];
    let _: () = msg_send![parent, addSubview: label];
    // Returned before the release: the caller may register the pair for the layout smoke, and the
    // parent holds the only owning reference from here on.
    let handle = label;
    release_obj(label);
    handle
}

/// Whether a rendered section header carries the role's ink and no explicit tracking.
///
/// The layout smoke reads the live label's colour components and its `NSKern` attribute and hands
/// them here; the unit tests below supply the old defect's values as counter-examples (the muted
/// ink and the mock's 0.44 tracking), so the assertion is known to be able to fail.
pub(crate) fn section_header_style_matches(
    color: [f64; 4],
    expected: [f64; 4],
    kern: Option<f64>,
) -> bool {
    // One 8-bit channel: both colours resolve to sRGB, so a larger delta is a different colour
    // rather than a rounding difference.
    let ink = color
        .iter()
        .zip(expected.iter())
        .all(|(actual, expected)| (actual - expected).abs() <= 1.0 / 255.0);
    let tracking = kern.is_none_or(|kern| kern.abs() <= 1e-9);
    ink && tracking
}

/// The ink that actually renders: an attributed foreground overrides the control's `textColor`.
///
/// The section-header smoke reads both and hands them here, so the override rule is one pure
/// function the counter-example tests can also drive.
pub(crate) fn rendered_header_ink(control: [f64; 4], attributed: Option<[f64; 4]>) -> [f64; 4] {
    attributed.unwrap_or(control)
}

/// Add a page title matching the HTML redesign's large, tight heading and return its height.
/// The 26pt size mirrors the design system's page-title role; the top-padding metric itself
/// lives in the SettingsPageHeader component, which passes the adjusted cursor here.
///
/// `top_cursor` is the cursor used by the page layout. The title keeps the same top inset while
/// growing downward when the localized text needs additional wrapped lines.
pub(super) unsafe fn add_page_title(
    parent: *mut AnyObject,
    text: &str,
    x: f64,
    top_cursor: f64,
    w: f64,
) -> f64 {
    const MIN_HEIGHT: f64 = 44.0;
    let label: *mut AnyObject = msg_send![class!(NSTextField), alloc];
    let label: *mut AnyObject = msg_send![
        label,
        initWithFrame: NSRect::new(NSPoint::new(x, 0.0), NSSize::new(w, MIN_HEIGHT))
    ];
    let _: () = msg_send![label, setBezeled: false];
    let _: () = msg_send![label, setDrawsBackground: false];
    let _: () = msg_send![label, setEditable: false];
    set_page_title_text(label, text);
    let _: () = msg_send![label, setAlignment: -1isize]; // NSTextAlignmentNatural
    let _: () = msg_send![label, setUsesSingleLineMode: false];
    let _: () = msg_send![label, setLineBreakMode: 0isize]; // NSLineBreakByWordWrapping
    if msg_send![label, respondsToSelector: sel!(setMaximumNumberOfLines:)] {
        let _: () = msg_send![label, setMaximumNumberOfLines: 3isize];
    }
    let _: () = msg_send![label, setPreferredMaxLayoutWidth: w.max(1.0)];
    let cell: *mut AnyObject = msg_send![label, cell];
    if !cell.is_null() && msg_send![cell, respondsToSelector: sel!(setTruncatesLastVisibleLine:)] {
        let _: () = msg_send![cell, setTruncatesLastVisibleLine: true];
    }
    let measured: NSSize = msg_send![label, sizeThatFits: NSSize::new(w.max(1.0), 10_000.0)];
    let title_height = if measured.height.is_finite() && measured.height > 0.0 {
        measured.height.ceil().max(MIN_HEIGHT)
    } else {
        MIN_HEIGHT
    };
    let _: () = msg_send![
        label,
        setFrame: NSRect::new(
            NSPoint::new(x, top_cursor + 10.0 - title_height),
            NSSize::new(w, title_height),
        )
    ];
    apply_settings_text_role(label, SettingsTextRole::Primary);
    // Vertical placement belongs to the page layout owner (no MinYMargin).
    let _: () = msg_send![label, setAutoresizingMask: 2u64];
    let _: () = msg_send![parent, addSubview: label];
    release_obj(label);
    title_height
}

pub(super) const ABOUT_APP_ICON_IDENTIFIER: &str = "settings-about-app-icon";
pub(super) const ABOUT_HEADER_CONTENT_LEADING_X: f64 = 0.0;
pub(super) const ABOUT_APP_ICON_RENDER_OVERFLOW: f64 = 2.0;

/// Draw the app's bundled icon in the About header.
pub(super) unsafe fn add_about_app_icon(parent: *mut AnyObject, x: f64, y: f64) {
    const ICON_SLOT_SIZE: f64 = 58.0;
    const ICON_RENDER_SIZE: f64 = 62.0;

    let slot: *mut AnyObject = msg_send![class!(NSView), alloc];
    let slot: *mut AnyObject = msg_send![
        slot,
        initWithFrame: NSRect::new(NSPoint::new(x, y), NSSize::new(ICON_SLOT_SIZE, ICON_SLOT_SIZE))
    ];
    let image = crate::load_embedded_app_icon();
    if !image.is_null() {
        let image_view: *mut AnyObject = msg_send![class!(NSImageView), alloc];
        let image_view: *mut AnyObject = msg_send![
            image_view,
            initWithFrame: NSRect::new(
                NSPoint::new(-ABOUT_APP_ICON_RENDER_OVERFLOW, -ABOUT_APP_ICON_RENDER_OVERFLOW),
                NSSize::new(ICON_RENDER_SIZE, ICON_RENDER_SIZE)
            )
        ];
        let _: () = msg_send![image_view, setImage: image];
        let _: () = msg_send![image_view, setImageScaling: 3isize];
        let _: () = msg_send![image_view, setImageFrameStyle: 0isize];
        let identifier = make_nsstring(ABOUT_APP_ICON_IDENTIFIER);
        let _: () = msg_send![image_view, setIdentifier: identifier];
        release_obj(identifier);
        let _: () = msg_send![slot, addSubview: image_view];
        release_obj(image_view);
        release_obj(image);
    }
    let _: () = msg_send![parent, addSubview: slot];
    release_obj(slot);
}

pub(super) extern "C" fn settings_decoration_hit_test(
    _self: *mut AnyObject,
    _cmd: Sel,
    _point: NSPoint,
) -> *mut AnyObject {
    callback_guard::nil("settings_decoration_hit_test", std::ptr::null_mut)
}

/// Flat detail-pane surface. The pane background is a solid `detail_bg` layer fill (no radial
/// gradient); the class only overrides `hitTest:` so the decoration never intercepts input.
pub(super) fn settings_pane_surface_view_class() -> *mut AnyObject {
    static CLASS: OnceLock<StaticClass> = OnceLock::new();
    StaticClass::register_once(&CLASS, c"OhMyTabSettingsPaneSurfaceView", || {
        build_class(
            c"OhMyTabSettingsPaneSurfaceView",
            class!(NSView),
            |builder| unsafe {
                builder.add_method::<AnyObject, _>(
                    sel!(hitTest:),
                    settings_decoration_hit_test
                        as unsafe extern "C" fn(*mut AnyObject, Sel, NSPoint) -> *mut AnyObject,
                );
            },
        )
    })
    .0 as *mut AnyObject
}

pub(super) const SETTINGS_CARD_STYLE_IDENTIFIER: &str = "com.ohmytab.settings-card";

/// Add a grouped settings card. Its surface and border define the container; settings cards do
/// not cast an elevation shadow.
pub(super) unsafe fn add_settings_card(parent: *mut AnyObject, frame: NSRect) -> *mut AnyObject {
    if frame.size.width <= 0.0 || frame.size.height <= 0.0 {
        return std::ptr::null_mut();
    }
    let palette = settings_palette();
    let card: *mut AnyObject = msg_send![class!(NSView), alloc];
    let card: *mut AnyObject = msg_send![card, initWithFrame: frame];
    let identifier = make_nsstring(SETTINGS_CARD_STYLE_IDENTIFIER);
    let _: () = msg_send![card, setIdentifier: identifier];
    CFRelease(identifier as *const c_void);
    let _: () = msg_send![card, setWantsLayer: true];
    let layer: *mut AnyObject = msg_send![card, layer];
    if !layer.is_null() {
        layer_set_background(layer, crate::ffi::hex_to_cg_color(palette.card_bg));
        let _: () = msg_send![layer, setCornerRadius: crate::theme::RADIUS_CARD];
        let _: () = msg_send![layer, setMasksToBounds: true];
        crate::ffi::layer_set_border(layer, crate::ffi::hex_to_cg_color(palette.card_border));
        let _: () = msg_send![layer, setBorderWidth: 1.0f64];
    }
    // Insert below controls and labels so the card never intercepts their mouse events.
    let _: () = msg_send![
        parent,
        addSubview: card,
        positioned: -1isize,
        relativeTo: std::ptr::null::<AnyObject>()
    ];

    release_obj(card);
    card
}

/// The card uses the section frame directly so its eight-point bottom inset remains visible.
pub(super) fn settings_card_rect(frame: NSRect) -> NSRect {
    frame
}

/// Draw the HTML `.row + .row` hairline inside a grouped card.
pub(super) unsafe fn add_row_separator(
    parent: *mut AnyObject,
    x: f64,
    y: f64,
    w: f64,
) -> *mut AnyObject {
    let frame = settings_row_separator_frame(x, y, w);
    let line: *mut AnyObject = msg_send![class!(NSView), alloc];
    let line: *mut AnyObject = msg_send![
        line,
        initWithFrame: frame
    ];
    let _: () = msg_send![line, setWantsLayer: true];
    let layer: *mut AnyObject = msg_send![line, layer];
    if !layer.is_null() {
        layer_set_background(
            layer,
            crate::ffi::hex_to_cg_color(settings_palette().separator),
        );
    }
    let _: () = msg_send![parent, addSubview: line];
    release_obj(line);
    line
}

fn settings_row_separator_frame(x: f64, y: f64, width: f64) -> NSRect {
    NSRect::new(NSPoint::new(x, y), NSSize::new(width.max(1.0), 1.0))
}

/// Add a standard row and also return its label pointer for conditional visibility.
///
/// The label/control are retained by the parent view after `addSubview`, so the pointers remain
/// valid after the local ownership is released.
fn derived_label_width(control_x: f64, label_x: f64, gap: f64) -> f64 {
    (control_x - label_x - gap).max(1.0)
}

pub(super) unsafe fn add_row_with_label(
    parent: *mut AnyObject,
    label_x: f64,
    y: f64,
    _label_w: f64,
    h: f64,
    label_text: &str,
    control: *mut AnyObject,
) -> (*mut AnyObject, *mut AnyObject) {
    // Derive the label's visual width from the control's leading edge. Call sites may pass a
    // legacy width for compatibility, but translated labels should not depend on per-string
    // 150/220pt patches.
    let control_frame: NSRect = msg_send![control, frame];
    let effective_label_w = derived_label_width(
        control_frame.origin.x,
        label_x,
        super::SETTINGS_CONTROL_LABEL_GAP,
    );
    let label: *mut AnyObject = msg_send![class!(NSTextField), alloc];
    let label: *mut AnyObject = msg_send![label, initWithFrame: NSRect::new(
        NSPoint::new(label_x, y),
        NSSize::new(effective_label_w, (h - 8.0).max(1.0)),
    )];
    let ns = make_nsstring(label_text);
    let _: () = msg_send![label, setStringValue: ns];
    CFRelease(ns as *const c_void);
    let _: () = msg_send![label, setBezeled: false];
    let _: () = msg_send![label, setDrawsBackground: false];
    let _: () = msg_send![label, setEditable: false];
    let font: *mut AnyObject = msg_send![
        class!(NSFont),
        systemFontOfSize: crate::theme::FONT_CONTROL,
        weight: crate::theme::FONT_WEIGHT_SETTING_LABEL
    ];
    let _: () = msg_send![label, setFont: font];
    // Left-aligned: the row label hugs the content area's left edge (NSTextAlignmentLeft = 0,
    // identical on arm64 and x86_64).
    let _: () = msg_send![label, setAlignment: -1isize]; // NSTextAlignmentNatural
    let label_color = settings_text_color(SettingsTextRole::Primary);
    let _: () = msg_send![label, setTextColor: label_color];
    let _: () = msg_send![label, setUsesSingleLineMode: false];
    let _: () = msg_send![label, setLineBreakMode: 0isize]; // NSLineBreakByWordWrapping
    if msg_send![label, respondsToSelector: sel!(setMaximumNumberOfLines:)] {
        let _: () = msg_send![label, setMaximumNumberOfLines: 2isize];
    }
    crate::ffi::set_text_field_line_height(
        label,
        crate::theme::line_height(
            crate::theme::FONT_CONTROL,
            crate::theme::LINE_HEIGHT_BODY_RATIO,
        ),
    );
    // Adaptive: label keeps fixed width, stays top- and left-anchored.
    // Vertical placement belongs to the page layout owner (no MinYMargin).
    let _: () = msg_send![label, setAutoresizingMask: 4u64];
    let _: () = msg_send![parent, addSubview: label];
    release_obj(label);
    // Adaptive: control stretches its width with the parent, stays top-anchored.
    // Vertical placement belongs to the page layout owner (no MinYMargin).
    let _: () = msg_send![control, setAutoresizingMask: 2u64];
    let _: () = msg_send![parent, addSubview: control];
    release_obj(control);
    (label, control)
}

/// The text block of one settings row, without its control: the shared title/caption typography and
/// placement (`FONT_CONTROL` title, `FONT_CAPTION` muted caption, the row's own 4/24pt insets).
///
/// The page row components use it for their labels, and so does a surface that draws settings rows
/// with no control at all (the sidebar's search results) -- one implementation of the row text, so
/// the two can never drift apart. `passthrough` makes the labels decline hit testing: when the row
/// itself is the control (a search result's jump), a click on the text has to reach it.
#[allow(clippy::too_many_arguments)]
pub(super) unsafe fn add_row_text_block(
    parent: *mut AnyObject,
    x: f64,
    y: f64,
    text_w: f64,
    row_h: f64,
    title: &str,
    caption: Option<&str>,
    passthrough: bool,
) -> (*mut AnyObject, Option<*mut AnyObject>) {
    const TITLE_H: f64 = 18.0;
    // The caption wraps instead of truncating (the mock's `.list-sub` never ellipsizes);
    // its height is measured so the row can grow to fit.
    let caption_h = caption
        .map(|c| wrapped_caption_height(c, text_w).max(CAPTION_H))
        .unwrap_or(0.0);
    let (title_y, caption_y) = row_text_block_y_positions(y, row_h, caption_h);
    let label_class: *mut AnyObject = if passthrough {
        passthrough_label_class()
    } else {
        AnyClass::get(c"NSTextField").expect("NSTextField") as *const AnyClass as *mut AnyObject
    };
    let title_label: *mut AnyObject = msg_send![label_class, alloc];
    let title_label: *mut AnyObject = msg_send![
        title_label,
        initWithFrame: NSRect::new(NSPoint::new(x, title_y), NSSize::new(text_w, TITLE_H))
    ];
    set_field(title_label, title);
    let _: () = msg_send![title_label, setBezeled: false];
    let _: () = msg_send![title_label, setDrawsBackground: false];
    let _: () = msg_send![title_label, setEditable: false];
    let _: () = msg_send![title_label, setSelectable: false];
    let _: () = msg_send![title_label, setUsesSingleLineMode: true];
    let _: () = msg_send![title_label, setLineBreakMode: 4isize]; // NSLineBreakByTruncatingTail
    let title_font: *mut AnyObject = msg_send![
        class!(NSFont),
        systemFontOfSize: crate::theme::FONT_CONTROL,
        weight: crate::theme::FONT_WEIGHT_SETTING_LABEL
    ];
    let _: () = msg_send![title_label, setFont: title_font];
    apply_settings_text_role(title_label, SettingsTextRole::Primary);
    let _: () = msg_send![title_label, setAutoresizingMask: 4u64];
    let _: () = msg_send![parent, addSubview: title_label];
    release_obj(title_label);

    let caption_label = caption.map(|caption| {
        let caption_label: *mut AnyObject = msg_send![label_class, alloc];
        let caption_label: *mut AnyObject = msg_send![
            caption_label,
            initWithFrame: NSRect::new(
                NSPoint::new(x, caption_y),
                NSSize::new(text_w, caption_h)
            )
        ];
        set_field(caption_label, caption);
        let _: () = msg_send![caption_label, setBezeled: false];
        let _: () = msg_send![caption_label, setDrawsBackground: false];
        let _: () = msg_send![caption_label, setEditable: false];
        let _: () = msg_send![caption_label, setSelectable: false];
        let _: () = msg_send![caption_label, setUsesSingleLineMode: false];
        let _: () = msg_send![caption_label, setLineBreakMode: 0isize]; // NSLineBreakByWordWrapping
        let _: () = msg_send![caption_label, setPreferredMaxLayoutWidth: text_w.max(1.0)];
        let caption_cell: *mut AnyObject = msg_send![caption_label, cell];
        if !caption_cell.is_null() {
            let _: () = msg_send![caption_cell, setWraps: true];
        }
        if msg_send![caption_label, respondsToSelector: sel!(setMaximumNumberOfLines:)] {
            let _: () = msg_send![caption_label, setMaximumNumberOfLines: 0isize];
        }
        // The row description keeps the caption face but takes the sheet's own line height and ink
        // (mock `.setting-desc`: 12px over 1.45, colour `--text-3`). Without the line height,
        // AppKit's default packed these multi-line descriptions tighter than the design.
        let caption_font: *mut AnyObject =
            msg_send![class!(NSFont), systemFontOfSize: crate::theme::FONT_SETTING_DESC];
        let _: () = msg_send![caption_label, setFont: caption_font];
        // Colour BEFORE the line height: `set_text_field_line_height` rebuilds the field's value as
        // an attributed string and takes the font and colour from the cell at that moment. Setting
        // the role afterwards was silently discarded -- the description rendered in the previous
        // ink (measured (70,70,70) instead of the sheet's `--text-3` (112,109,104)).
        apply_settings_text_role(caption_label, SettingsTextRole::SettingDesc);
        crate::ffi::set_text_field_line_height(
            caption_label,
            crate::theme::line_height(
                crate::theme::FONT_SETTING_DESC,
                crate::theme::LINE_HEIGHT_SETTING_DESC_RATIO,
            ),
        );
        let _: () = msg_send![caption_label, setAutoresizingMask: 4u64];
        let _: () = msg_send![parent, addSubview: caption_label];
        release_obj(caption_label);
        caption_label
    });
    (title_label, caption_label)
}

/// Return AppKit-frame origins for the title and optional caption. AppKit's view coordinates grow
/// upward, so the caption is below the title even though it has the lower y origin.
/// One-line caption height and the gap below the title; shared by the block layout and by
/// `captioned_row_height`, so the measured row and the drawn stack cannot disagree.
const CAPTION_H: f64 = 16.0;
const TITLE_CAPTION_GAP: f64 = 3.0;

fn row_text_block_y_positions(y: f64, row_h: f64, caption_h: f64) -> (f64, f64) {
    const TITLE_H: f64 = 18.0;
    if caption_h > 0.0 {
        let stack_h = TITLE_H + TITLE_CAPTION_GAP + caption_h;
        let caption_y = y + (row_h - stack_h) / 2.0;
        let title_y = caption_y + caption_h + TITLE_CAPTION_GAP;
        (title_y, caption_y)
    } else {
        (y + (row_h - TITLE_H) / 2.0, y)
    }
}

/// The measured height of `caption` wrapped at `width` in the caption font: `boundingRect`
/// with line-fragment layout, the same probe `text_style` uses for wrapped cells.
pub(super) unsafe fn wrapped_caption_height(text: &str, width: f64) -> f64 {
    if text.is_empty() {
        return 0.0;
    }
    let font: *mut AnyObject =
        msg_send![class!(NSFont), systemFontOfSize: crate::theme::FONT_SETTING_DESC];
    let ns = make_nsstring(text);
    let len: usize = msg_send![ns, length];
    let storage: *mut AnyObject = msg_send![class!(NSMutableAttributedString), alloc];
    let storage: *mut AnyObject = msg_send![
        storage,
        initWithString: ns,
        attributes: std::ptr::null_mut::<AnyObject>()
    ];
    CFRelease(ns as *const c_void);
    let font_key = make_nsstring("NSFont");
    let _: () =
        msg_send![storage, addAttribute: font_key, value: font, range: NSRange::new(0, len)];
    CFRelease(font_key as *const c_void);
    // The drawn label carries the row description's line height, so the probe must too: measuring
    // with the packed default under-reports every wrapped line by the extra leading and the row
    // would clip its own last line.
    let paragraph: *mut AnyObject = msg_send![class!(NSMutableParagraphStyle), new];
    let _: () = msg_send![
        paragraph,
        setMinimumLineHeight: crate::theme::line_height(
            crate::theme::FONT_SETTING_DESC,
            crate::theme::LINE_HEIGHT_SETTING_DESC_RATIO,
        )
    ];
    let _: () = msg_send![
        paragraph,
        setMaximumLineHeight: crate::theme::line_height(
            crate::theme::FONT_SETTING_DESC,
            crate::theme::LINE_HEIGHT_SETTING_DESC_RATIO,
        )
    ];
    let paragraph_key = make_nsstring("NSParagraphStyle");
    let _: () = msg_send![
        storage,
        addAttribute: paragraph_key,
        value: paragraph,
        range: NSRange::new(0, len)
    ];
    CFRelease(paragraph_key as *const c_void);
    release_obj(paragraph);
    let laid_out: NSRect = msg_send![
        storage,
        boundingRectWithSize: NSSize::new(width.max(1.0), 1.0e4),
        options: 1usize // NSStringDrawingUsesLineFragmentOrigin
    ];
    release_obj(storage);
    laid_out.size.height
}

/// The height a caption label's CELL will use for `text` at `width`, on the design's caption grid.
///
/// `wrapped_caption_height` probes the attributed string, which reports the width it is handed as
/// usable; the label the renderer actually draws is an `NSTextField`, and its cell reserves a
/// horizontal inset, so it wraps a few points earlier. A copy whose natural width lands in that gap
/// measured as one line and drew as TWO: the row and the frame were sized for one line and the
/// second line was clipped (the clipboard recorder's recording copy, measured 218.5pt in a 220pt
/// frame). Asking the cell answers what will really be drawn.
///
/// It returns the height the CELL reports, not a count of lines times the design's 16pt caption
/// step: the drawn line box is `FONT_SETTING_DESC * LINE_HEIGHT_SETTING_DESC_RATIO` (17.4pt) tall,
/// and a two-line frame snapped to 2 * 16 = 32 clipped its second line. Described captioned rows
/// size their copy the same way (the measured subtitle height), so the two agree.
pub(super) unsafe fn caption_cell_height(text: &str, width: f64) -> f64 {
    if text.is_empty() {
        return 0.0;
    }
    let label: *mut AnyObject = msg_send![class!(NSTextField), alloc];
    let label: *mut AnyObject = msg_send![label, initWithFrame: NSRect::new(
        NSPoint::new(0.0, 0.0),
        NSSize::new(width.max(1.0), 1.0)
    )];
    set_field(label, text);
    let _: () = msg_send![label, setBezeled: false];
    let _: () = msg_send![label, setDrawsBackground: false];
    let _: () = msg_send![label, setEditable: false];
    let _: () = msg_send![label, setSelectable: false];
    let _: () = msg_send![label, setUsesSingleLineMode: false];
    let _: () = msg_send![label, setLineBreakMode: 0isize]; // NSLineBreakByWordWrapping
    let font: *mut AnyObject =
        msg_send![class!(NSFont), systemFontOfSize: crate::theme::FONT_SETTING_DESC];
    let _: () = msg_send![label, setFont: font];
    // The line height is what the drawn caption carries, and it moves the measured wrap.
    crate::ffi::set_text_field_line_height(
        label,
        crate::theme::line_height(
            crate::theme::FONT_SETTING_DESC,
            crate::theme::LINE_HEIGHT_SETTING_DESC_RATIO,
        ),
    );
    let cell: *mut AnyObject = msg_send![label, cell];
    let measured: NSSize = msg_send![
        cell,
        cellSizeForBounds: NSRect::new(NSPoint::new(0.0, 0.0), NSSize::new(width.max(1.0), 1.0e4))
    ];
    release_obj(label);
    measured.height.max(crate::theme::line_height(
        crate::theme::FONT_SETTING_DESC,
        crate::theme::LINE_HEIGHT_SETTING_DESC_RATIO,
    ))
}

/// The row height a `captioned` row needs for `caption` wrapped at `text_w`: the mock's
/// `.setting-row` is `min-height: 56px`, so the row grows rather than clipping the
/// description. The 19pt padding keeps the 56pt one-line row unchanged (18+3+16+19 = 56).
pub(super) unsafe fn captioned_row_height(caption: &str, text_w: f64) -> f64 {
    captioned_row_height_for(wrapped_caption_height(caption, text_w))
}

/// The same rule for a caption height that was measured as the CELL will use it
/// (`caption_cell_height`), for a page that draws its own captioned row. The measured height is
/// used as-is, exactly like a described captioned row's measured subtitle height.
pub(super) fn captioned_row_height_for(caption_h: f64) -> f64 {
    let stack = 18.0 + TITLE_CAPTION_GAP + caption_h.max(CAPTION_H);
    (stack + 19.0).max(crate::settings::components::SettingsLayout::SINGLE_LINE_ROW_H)
}

/// The class of a label that declines hit testing: a row whose whole surface is the control needs
/// the press to fall through its text to the row.
fn passthrough_label_class() -> *mut AnyObject {
    static CLASS: OnceLock<StaticClass> = OnceLock::new();
    crate::ffi::StaticClass::register_once(&CLASS, c"OhMyTabPassthroughLabel", || {
        crate::ffi::build_class(
            c"OhMyTabPassthroughLabel",
            class!(NSTextField),
            |builder| unsafe {
                builder.add_method::<AnyObject, _>(
                    sel!(hitTest:),
                    passthrough_label_hit_test
                        as unsafe extern "C" fn(*mut AnyObject, Sel, NSPoint) -> *mut AnyObject,
                );
            },
        )
    })
    .0 as *mut AnyObject
}

/// The class of a decoration that must never take a click: the row flash draws over a row's own
/// controls, so it declines hit testing and leaves them reachable while it fades.
pub(super) fn passthrough_view_class() -> *mut AnyObject {
    static CLASS: OnceLock<StaticClass> = OnceLock::new();
    crate::ffi::StaticClass::register_once(&CLASS, c"OhMyTabPassthroughDecoration", || {
        crate::ffi::build_class(
            c"OhMyTabPassthroughDecoration",
            class!(NSView),
            |builder| unsafe {
                builder.add_method::<AnyObject, _>(
                    sel!(hitTest:),
                    passthrough_label_hit_test
                        as unsafe extern "C" fn(*mut AnyObject, Sel, NSPoint) -> *mut AnyObject,
                );
            },
        )
    })
    .0 as *mut AnyObject
}

extern "C" fn passthrough_label_hit_test(
    _this: *mut AnyObject,
    _cmd: Sel,
    _point: NSPoint,
) -> *mut AnyObject {
    callback_guard::nil("passthrough_label_hit_test", std::ptr::null_mut)
}

#[allow(clippy::too_many_arguments)]
pub(super) unsafe fn add_captioned_row(
    parent: *mut AnyObject,
    x: f64,
    y: f64,
    text_w: f64,
    row_h: f64,
    title: &str,
    caption: &str,
    control: *mut AnyObject,
) -> (*mut AnyObject, *mut AnyObject, *mut AnyObject) {
    // One implementation of the row's text: the same block the control-less surfaces use.
    let (title_label, caption_label) =
        add_row_text_block(parent, x, y, text_w, row_h, title, Some(caption), false);
    let caption_label = caption_label.expect("a captioned row carries a caption");
    // Neither label carries a tooltip outlet. A hover bubble over the caption repeated the text the
    // user was already reading (removed on 2026-10-23), and native `setToolTip:` is not an option
    // either: AppKit's help-tag window is not dismissed when the page is hidden or rebuilt, so the
    // tag can be stranded on screen (2026-10-04).
    if cfg!(debug_assertions) {
        let caption_tip: *mut AnyObject = msg_send![caption_label, toolTip];
        let title_tip: *mut AnyObject = msg_send![title_label, toolTip];
        debug_assert!(
            caption_tip.is_null() && title_tip.is_null(),
            "captioned row labels must not carry a native setToolTip:"
        );
    }
    let _: () = msg_send![control, setAutoresizingMask: 2u64];
    let _: () = msg_send![parent, addSubview: control];
    release_obj(control);
    (title_label, caption_label, control)
}

/// A single-line settings row; the component layer centers its label and control inside the
/// shared visual height. Rows that genuinely need wrapping should use a dedicated multi-line layout.
#[allow(clippy::too_many_arguments)]
pub(super) unsafe fn add_tall_row(
    parent: *mut AnyObject,
    label_x: f64,
    y: f64,
    label_w: f64,
    h: f64,
    label_text: &str,
    control: *mut AnyObject,
) -> (*mut AnyObject, *mut AnyObject) {
    let label: *mut AnyObject = msg_send![class!(NSTextField), alloc];
    let label: *mut AnyObject = msg_send![label, initWithFrame: NSRect::new(NSPoint::new(label_x, y + 4.0), NSSize::new(label_w, h - 8.0))];
    let ns = make_nsstring(label_text);
    let _: () = msg_send![label, setStringValue: ns];
    CFRelease(ns as *const c_void);
    let _: () = msg_send![label, setBezeled: false];
    let _: () = msg_send![label, setDrawsBackground: false];
    let _: () = msg_send![label, setEditable: false];
    let _: () = msg_send![label, setAlignment: -1isize]; // NSTextAlignmentNatural
    let label_color = settings_text_color(SettingsTextRole::Primary);
    let _: () = msg_send![label, setTextColor: label_color];
    // Same regular weight as every other settings row title; the system's emphasis face made the
    // popup rows read heavier than the switch rows beside them.
    let font: *mut AnyObject = msg_send![
        class!(NSFont),
        systemFontOfSize: crate::theme::FONT_CONTROL,
        weight: crate::theme::FONT_WEIGHT_SETTING_LABEL
    ];
    let _: () = msg_send![label, setFont: font];
    let _: () = msg_send![label, setUsesSingleLineMode: false];
    let _: () = msg_send![label, setLineBreakMode: 0isize]; // NSLineBreakByWordWrapping
    if msg_send![label, respondsToSelector: sel!(setMaximumNumberOfLines:)] {
        let _: () = msg_send![label, setMaximumNumberOfLines: 2isize];
    }
    if msg_send![label, respondsToSelector: sel!(setTruncatesLastVisibleLine:)] {
        let _: () = msg_send![label, setTruncatesLastVisibleLine: true];
    }
    crate::ffi::set_text_field_line_height(
        label,
        crate::theme::line_height(
            crate::theme::FONT_CONTROL,
            crate::theme::LINE_HEIGHT_BODY_RATIO,
        ),
    );
    // Vertical placement belongs to the page layout owner (no MinYMargin).
    let _: () = msg_send![label, setAutoresizingMask: 4u64];
    let _: () = msg_send![parent, addSubview: label];
    release_obj(label);
    // Vertical placement belongs to the page layout owner (no MinYMargin).
    let _: () = msg_send![control, setAutoresizingMask: 2u64];
    let _: () = msg_send![parent, addSubview: control];
    release_obj(control);
    (label, control)
}

/// Style an NSPopUpButton with the HTML `.field` look: a rounded light-gray surface, no
/// bezel, so the Device/Scroll-mode dropdowns match the flat reference control.
pub(super) unsafe fn style_flat_popup(popup: *mut AnyObject) {
    let _: () = msg_send![popup, setBezelStyle: 0isize];
    let _: () = msg_send![popup, setControlSize: 0isize]; // Regular
    let _: () = msg_send![popup, setWantsLayer: true];
    let layer: *mut AnyObject = msg_send![popup, layer];
    if !layer.is_null() {
        let _: () = msg_send![layer, setCornerRadius: crate::theme::RADIUS_CONTROL];
        let _: () = msg_send![layer, setMasksToBounds: true];
        let palette = settings_palette();
        crate::ffi::layer_set_background(layer, crate::ffi::hex_to_cg_color(palette.field_bg));
        crate::ffi::layer_set_border(layer, crate::ffi::hex_to_cg_color(palette.card_border));
        let _: () = msg_send![layer, setBorderWidth: 1.0f64];
    }
    let palette = settings_palette();
    let tint = crate::ffi::hex_to_ns_color(palette.primary_text);
    let _: () = msg_send![popup, setContentTintColor: tint];
    let cell: *mut AnyObject = msg_send![popup, cell];
    if !cell.is_null() && msg_send![cell, respondsToSelector: sel!(setTextColor:)] {
        let _: () = msg_send![cell, setTextColor: tint];
    }
}

/// Create one transparent, vertically scrolling settings page above the fixed footer. The
/// document view keeps AppKit's normal bottom-left coordinate system so the existing layout
/// code can continue to position controls from a top cursor.
pub(super) unsafe fn make_settings_page(
    parent: *mut AnyObject,
    frame: NSRect,
    document_h: f64,
    hidden: bool,
) -> (*mut AnyObject, *mut AnyObject) {
    let scroll: *mut AnyObject = msg_send![class!(NSScrollView), alloc];
    let scroll: *mut AnyObject = msg_send![scroll, initWithFrame: frame];
    // FullSizeContentView lets the scroll view reach into the title bar, so AppKit auto-adds a
    // top content inset. Without disabling it, the real scrollable top sits below the geometric
    // doc top, so scrollToPoint(0, doc_h - clip_h) never lands at the very top (the Mouse title
    // looks flush yet the scrollbar can still rise). Disable the auto inset and force zero inset.
    let _: () = msg_send![scroll, setAutomaticallyAdjustsContentInsets: false];
    let _: () = msg_send![scroll, setContentInsets: NSEdgeInsets { top: 0.0, left: 0.0, bottom: 0.0, right: 0.0 }];
    let _: () = msg_send![scroll, setBorderType: 0u64];
    let _: () = msg_send![scroll, setDrawsBackground: false];
    let _: () = msg_send![scroll, setHasHorizontalScroller: false];
    let _: () = msg_send![scroll, setHasVerticalScroller: true];
    let _: () = msg_send![scroll, setAutohidesScrollers: true];
    let _: () = msg_send![scroll, setScrollerStyle: 1isize]; // overlay
    let _: () = msg_send![scroll, setAutoresizingMask: 18u64];
    let _: () = msg_send![scroll, setHidden: hidden];

    let clip: *mut AnyObject = msg_send![scroll, contentView];
    let _: () = msg_send![clip, setDrawsBackground: false];

    let document: *mut AnyObject = msg_send![class!(NSView), alloc];
    // The document must never be shorter than the viewport: a non-flipped document shorter
    // than its clip gets pinned to the clip's BOTTOM by AppKit, shifting all content down by
    // (clip - document) -- the quick-actions page (728 < window 752) shifted 24pt for exactly
    // this reason.
    let document_h = document_h.max(frame.size.height);
    let document: *mut AnyObject = msg_send![
        document,
        initWithFrame: NSRect::new(
            NSPoint::new(0.0, 0.0),
            NSSize::new(frame.size.width, document_h),
        )
    ];
    // The document is NOT width-sizable (top-anchored only). It used to be NSViewWidthSizable: when the
    // system switched the scroller to space-taking legacy, the clip lost 17pt, the document shrank with
    // it, and width-flexible self-drawn controls inside (the switch 38 -> 21, action buttons shifted
    // 17pt left) got squeezed out of shape. Content width is decided by the scroller resync logic, not
    // by AppKit's tiling.
    let _: () = msg_send![document, setAutoresizingMask: 8u64];
    let _: () = msg_send![scroll, setDocumentView: document];
    let _: () = msg_send![parent, addSubview: scroll];

    // Scroll to the TOP of the document so the page opens with the title flush at the top edge.
    // Measure the clip's real bounds height AFTER the doc view is attached (a frame-based guess
    // can be stale before layout and leaves the scrollbar mid-track).
    let clip_bounds: NSRect = msg_send![clip, bounds];
    let top_origin = (document_h - clip_bounds.size.height).max(0.0);
    let _: () = msg_send![clip, scrollToPoint: NSPoint::new(0.0, top_origin)];
    let _: () = msg_send![scroll, reflectScrolledClipView: clip];
    // The page starts at its own top by definition: a stale clip origin inherited from before
    // the viewport was re-floored (the settings page begins under the title-bar band) would show
    // the page mid-scroll on open.
    let _: () = msg_send![scroll, scrollPoint: NSPoint::new(0.0, 0.0)];
    let top_bounds = NSRect::new(
        NSPoint::new(0.0, 0.0),
        NSSize::new(clip_bounds.size.width, clip_bounds.size.height),
    );
    let _: () = msg_send![clip, setBounds: top_bounds];
    let _: () = msg_send![scroll, reflectScrolledClipView: clip];

    release_obj(document);
    release_obj(scroll);
    (scroll, document)
}

/// Pure rectangle predicates shared by the debug validator and headless layout tests.
pub(super) fn rects_overlap(a: NSRect, b: NSRect, epsilon: f64) -> bool {
    let left = a.origin.x.max(b.origin.x);
    let right = (a.origin.x + a.size.width).min(b.origin.x + b.size.width);
    let bottom = a.origin.y.max(b.origin.y);
    let top = (a.origin.y + a.size.height).min(b.origin.y + b.size.height);
    right - left > epsilon && top - bottom > epsilon
}

pub(super) fn rect_inside(outer: NSRect, inner: NSRect, margin: f64) -> bool {
    inner.origin.x >= outer.origin.x + margin
        && inner.origin.y >= outer.origin.y + margin
        && inner.origin.x + inner.size.width <= outer.origin.x + outer.size.width - margin
        && inner.origin.y + inner.size.height <= outer.origin.y + outer.size.height - margin
}

#[derive(Clone)]
struct DebugLayoutEntry {
    index: usize,
    /// The view's class name, so a diagnostic can say WHICH control escaped.
    class: String,
    frame: NSRect,
    interactive: bool,
    embedded_in_button: bool,
    text_required_height: Option<f64>,
    text_value: Option<String>,
}

/// Collect descendant frames in document coordinates.
///
/// Manual settings layout uses several nested AppKit views, and some of them are flipped (the Mouse
/// page's binding table, the About page's update host), so accumulating local origins would report
/// a flipped container's children at nonsense positions. Asking the document to convert each frame
/// handles flips, offsets and future nesting in one call.
unsafe fn collect_debug_layout(
    document: *mut AnyObject,
    view: *mut AnyObject,
    entries: &mut Vec<DebugLayoutEntry>,
    inside_native_control: bool,
    inside_button: bool,
) {
    if view.is_null() {
        return;
    }
    let subviews: *mut AnyObject = msg_send![view, subviews];
    let count: usize = if subviews.is_null() {
        0
    } else {
        msg_send![subviews, count]
    };
    for index in 0..count {
        let child: *mut AnyObject = msg_send![subviews, objectAtIndex: index as isize];
        if child.is_null() || msg_send![child, isHidden] {
            continue;
        }
        let local: NSRect = msg_send![child, frame];
        // `frame` is expressed in the superview's coordinates, so convert from there (AppKit's
        // conversion also accounts for a flipped container, which a naive sum cannot).
        let superview: *mut AnyObject = msg_send![child, superview];
        let frame: NSRect = if superview.is_null() {
            local
        } else {
            msg_send![document, convertRect: local, fromView: superview]
        };
        let interactive = msg_send![child, isKindOfClass: class!(NSButton)]
            || msg_send![child, isKindOfClass: class!(NSSlider)]
            || msg_send![child, isKindOfClass: class!(NSColorWell)]
            || msg_send![child, isKindOfClass: class!(NSSegmentedControl)]
            || msg_send![child, isKindOfClass: class!(NSPopUpButton)];
        let is_button: bool = msg_send![child, isKindOfClass: class!(NSButton)];
        let is_text = msg_send![child, isKindOfClass: class!(NSTextField)];
        let is_wrapping_text = if is_text {
            let single_line: bool = msg_send![child, usesSingleLineMode];
            let line_break_mode: isize = msg_send![child, lineBreakMode];
            !single_line && line_break_mode == 0 // NSLineBreakByWordWrapping
        } else {
            false
        };
        // Native controls other than NSButton contain internal text views that are implementation
        // details. Custom settings buttons, however, draw their localized title in a child label;
        // inspect that label's fit while excluding it from peer-overlap checks.
        if !inside_native_control && (interactive || is_text) {
            let text_value = if is_text {
                let value: *mut AnyObject = msg_send![child, stringValue];
                let utf8: *const std::ffi::c_char = msg_send![value, UTF8String];
                if utf8.is_null() {
                    None
                } else {
                    Some(
                        std::ffi::CStr::from_ptr(utf8)
                            .to_string_lossy()
                            .into_owned(),
                    )
                }
            } else {
                None
            };
            let text_required_height = if is_wrapping_text {
                full_wrapped_text_size(child, local.size.width).map(|measured| measured.height)
            } else {
                None
            };
            let class: *mut AnyObject = msg_send![child, className];
            let class: *const std::os::raw::c_char = msg_send![class, UTF8String];
            let class = if class.is_null() {
                String::new()
            } else {
                std::ffi::CStr::from_ptr(class)
                    .to_string_lossy()
                    .into_owned()
            };
            entries.push(DebugLayoutEntry {
                index,
                class,
                frame,
                interactive: interactive && !inside_button,
                embedded_in_button: is_text && inside_button,
                text_required_height,
                text_value,
            });
        }
        // A native control's subviews are implementation details (the segmented control builds its
        // own cells); only a custom `NSButton` carries a label we drew and must inspect.
        let next_inside_native_control = inside_native_control || (interactive && !is_button);
        collect_debug_layout(
            document,
            child,
            entries,
            next_inside_native_control,
            inside_button || is_button,
        );
    }
}

/// Validate the real AppKit page tree when explicitly requested during development. This catches
/// controls crossing peer labels or controls and frames escaping the document. Native controls'
/// internal descendants are excluded because they are not peer layout items.
pub(super) unsafe fn debug_validate_settings_page(scroll: *mut AnyObject, name: &str) {
    if !cfg!(debug_assertions) {
        return;
    }
    // The switch rides argv: `--layout-debug` opts in explicitly, and the `--smoke-settings-layout`
    // smoke path implies it (these assertions are exactly what it validates). This used to read an
    // environment variable that the smoke path set with set_var; both sides are argv-only now.
    if !crate::dev_flags::present("layout-debug")
        && !crate::dev_flags::present("smoke-settings-layout")
    {
        return;
    }
    if scroll.is_null() {
        panic!("[settings-layout] {name}: scroll view is null");
    }
    let document: *mut AnyObject = msg_send![scroll, documentView];
    if document.is_null() {
        panic!("[settings-layout] {name}: document view is null");
    }
    let document_bounds: NSRect = msg_send![document, bounds];
    let mut entries = Vec::new();
    collect_debug_layout(document, document, &mut entries, false, false);
    let mut errors = Vec::new();
    let document_rect = NSRect::new(NSPoint::new(0.0, 0.0), document_bounds.size);
    collect_switch_visual_errors(document, &mut errors);
    for entry in &entries {
        if !rect_inside(document_rect, entry.frame, -1.0) {
            // Name the bound AND the view: without both, the reader cannot tell a control placed
            // past a too-narrow document from one placed outside a short document, nor which
            // control it was.
            errors.push(format!(
                "view[{}] {} escapes document {:?}: {:?}",
                entry.index, entry.class, document_rect, entry.frame
            ));
        }
        if let Some(required_height) = entry.text_required_height {
            if required_height > entry.frame.size.height + 1.0 {
                errors.push(format!(
                    "text[{}] {:?} needs {:.1}pt but frame is {:.1}pt high: {:?}",
                    entry.index,
                    entry.text_value,
                    required_height,
                    entry.frame.size.height,
                    entry.frame
                ));
            }
        }
    }
    for (left_index, left) in entries.iter().enumerate() {
        for right in entries.iter().skip(left_index + 1) {
            // Text labels may overlap another label in a deliberately stacked description row,
            // but an interactive control must never intersect a label or another control.
            if (left.interactive || right.interactive)
                && !left.embedded_in_button
                && !right.embedded_in_button
                && rects_overlap(left.frame, right.frame, 0.5)
            {
                errors.push(format!(
                    "views overlap: [{}] {:?} × [{}] {:?}",
                    left.index, left.frame, right.index, right.frame
                ));
            }
        }
    }
    if !errors.is_empty() {
        // Log the details before panicking: the panic message itself is a single multi-line write
        // that the logger's stderr capture does not keep intact.
        for error in &errors {
            crate::log_info!("[settings-layout] {name}: {error}");
        }
        panic!("[settings-layout] {name}:\n{}", errors.join("\n"));
    }
}

unsafe fn collect_switch_visual_errors(view: *mut AnyObject, errors: &mut Vec<String>) {
    if view.is_null() {
        return;
    }
    if msg_send![view, isKindOfClass: html_switch_class()] {
        let bounds: NSRect = msg_send![view, bounds];
        let layer: *mut AnyObject = msg_send![view, layer];
        if layer.is_null() {
            errors.push("switch track layer is missing".into());
        } else {
            let track_radius: f64 = msg_send![layer, cornerRadius];
            let track_limit = bounds.size.width.min(bounds.size.height) / 2.0;
            if bounds.size.width <= 0.0
                || bounds.size.height <= 0.0
                || !track_radius.is_finite()
                || track_radius > track_limit + 0.01
            {
                errors.push(format!(
                    "switch track is not drawable: bounds={bounds:?} radius={track_radius:.1}"
                ));
            }
        }

        let knob = html_switch_knob(view);
        if knob.is_null() {
            errors.push("switch knob layer is missing".into());
        } else {
            let knob_frame: NSRect = msg_send![knob, frame];
            let knob_radius: f64 = msg_send![knob, cornerRadius];
            let knob_limit = knob_frame.size.width.min(knob_frame.size.height) / 2.0;
            if knob_frame.size.width <= 0.0
                || knob_frame.size.height <= 0.0
                || !knob_radius.is_finite()
                || knob_radius > knob_limit + 0.01
            {
                errors.push(format!(
                    "switch knob is not drawable: frame={knob_frame:?} radius={knob_radius:.1}"
                ));
            }
        }
    }

    let subviews: *mut AnyObject = msg_send![view, subviews];
    if subviews.is_null() {
        return;
    }
    let count: usize = msg_send![subviews, count];
    for index in 0..count {
        let child: *mut AnyObject = msg_send![subviews, objectAtIndex: index];
        collect_switch_visual_errors(child, errors);
    }
}

/// Scroll a settings page's clip view to the top. Call this after the window has been laid out:
/// a frame-time scrollToPoint gets reset by AppKit's first layout pass, leaving the scrollbar
/// mid-track. The page scroll views are the same views stored on SettingsUi (general_view, etc.).
pub(super) unsafe fn scroll_page_to_top(scroll: *mut AnyObject) {
    if scroll.is_null() {
        return;
    }
    let clip: *mut AnyObject = msg_send![scroll, contentView];
    let doc: *mut AnyObject = msg_send![scroll, documentView];
    let doc_frame: NSRect = msg_send![doc, frame];
    let clip_bounds: NSRect = msg_send![clip, bounds];
    let top_origin = (doc_frame.size.height - clip_bounds.size.height).max(0.0);
    let _: () = msg_send![clip, scrollToPoint: NSPoint::new(0.0, top_origin)];
    let _: () = msg_send![scroll, reflectScrolledClipView: clip];
    let after: NSRect = msg_send![clip, bounds];
    log_debug!(
        "[settings] scroll_page_to_top: doc_h={:.1} clip_h={:.1} top_origin={:.1} -> clip_oy_after={:.1}",
        doc_frame.size.height,
        clip_bounds.size.height,
        top_origin,
        after.origin.y
    );
}

#[cfg(test)]
mod tests {
    /// The accent ring is due for EITHER state, which is what keeps a focus change and a capture
    /// from clearing each other's ring: two writers on one layer border cannot be independent.
    #[test]
    fn the_accent_ring_is_due_for_focus_or_listening() {
        use super::RingState;
        let none = RingState::default();
        let focused = RingState {
            focused: true,
            listening: false,
        };
        let listening = RingState {
            focused: false,
            listening: true,
        };
        let both = RingState {
            focused: true,
            listening: true,
        };
        assert!(!none.wants_accent(), "resting");
        assert!(focused.wants_accent(), "keyboard focus");
        assert!(listening.wants_accent(), "a capture that is waiting");
        assert!(both.wants_accent(), "both reasons at once");
    }

    use crate::smoke_verdict::smoke_runner;

    /// A settings row can be retired from the page while its refresher still walks every known
    /// control id: the handle is then null, and objc2 panics on a nil receiver. Writing to it used to
    /// take the whole settings window down with `messsaging setStringValue: to nil`; the writer is a
    /// no-op instead, so a missing row can never crash the page that no longer draws it.
    #[test]
    fn set_field_tolerates_a_retired_control() {
        unsafe { super::set_field(std::ptr::null_mut(), 18.0) };
    }

    /// `make_switch` must place its initial state WITHOUT the animated state setter.
    ///
    /// The defect this locks out: construction used to call the overridden `setState:` on the fresh
    /// switch, which starts a knob spring whenever `checked` is true -- so every settings-content
    /// rebuild replayed an off->on animation on every enabled switch (the reported "switches close
    /// and reopen" flicker). A behavioural readback cannot catch a regression here: the old animated
    /// path also ends with state 1 and the model knob frame at the ON x (it only ADDS a spring), and
    /// CALayer's animation list is emptied under Reduce Motion. The construction sequence itself is
    /// therefore asserted from the source: the initial state must go through the SUPER setter (the
    /// documented pattern in this file) and the first visual pass must be transition-free (`None`).
    /// Restoring the old `msg_send![sw, setState: ...]` line fails the first assertion immediately.
    #[test]
    fn make_switch_sets_its_initial_state_without_the_animated_setter() {
        let source = include_str!("widgets.rs");
        let start = source
            .find("pub(super) unsafe fn make_switch(")
            .expect("make_switch is in this file");
        let body = &source[start..];
        let end = body.find("\n}\n").expect("make_switch's closing brace");
        let body = &body[..end];
        // The super call is the ONLY sanctioned route for construction-time state.
        assert!(
            body.contains(
                "ObjcSuper::for_defined_class(sw as *mut c_void, html_switch_class_handle())"
            ),
            "make_switch must set its initial state through the SUPER setter so the overridden \
             animated setter never sees construction: {body}"
        );
        assert!(
            body.contains("send(&mut sup, sel!(setState:), 1)"),
            "the super route must be the one that carries the initial ON state: {body}"
        );
        // No direct, overridden-setter state write on the freshly created switch. The old line was
        // `msg_send![sw, setState: if checked ...]`; any revival of it fails this scan.
        assert!(
            !body.contains("msg_send![sw, setState:"),
            "make_switch must not call the overridden setState: during construction: {body}"
        );
        // The first visual pass is transition-free by construction; no animation may be created in
        // the constructor itself.
        assert!(
            body.contains("html_switch_apply_visual(sw, None)"),
            "construction paints the final position with no transition: {body}"
        );
        assert!(
            !body.contains("CASpringAnimation") && !body.contains("addAnimation"),
            "make_switch must not animate anything itself: {body}"
        );
    }

    use super::{
        derived_label_width, html_switch_knob_radius, html_switch_track_radius,
        pixel_rows_to_parent_span, rect_inside, rects_overlap, row_text_block_y_positions,
        sidebar_hover_fill, sidebar_label_frame_y, slider_should_reset, stepped_slider_ticks,
        switch_hit_bounds, SidebarLabelGeometry, HTML_SWITCH_H, HTML_SWITCH_KNOB_D, HTML_SWITCH_W,
        SIDEBAR_HOVERED,
    };
    // The smoke test sends ObjC messages directly (building an NSEvent, driving mouseDown:).
    use crate::ffi::release_obj;
    use objc2::runtime::AnyObject;
    use objc2::{class, msg_send, sel};
    use objc2_foundation::{NSPoint, NSRect, NSSize};
    use std::ffi::c_void;

    #[test]
    fn captioned_row_text_uses_reference_gap_and_centers_as_a_block() {
        let (title_y, caption_y) = row_text_block_y_positions(100.0, 56.0, 16.0);
        assert!((title_y - (caption_y + 16.0 + 3.0)).abs() < 1e-9);
        let block_bottom = caption_y;
        let block_top = title_y + 18.0;
        assert!(((block_top + block_bottom) / 2.0 - 128.0).abs() < 1e-9);

        let (title_y, _) = row_text_block_y_positions(100.0, 56.0, 0.0);
        assert!((title_y - 119.0).abs() < 1e-9);
    }

    /// The cap slider snaps to whole tens, so AppKit must be told there are ten marks (10..=100 step
    /// 10 is 10, 20, ... 100). A wrong count would either let the knob rest between steps or misplace
    /// the ends.
    #[test]
    fn stepped_slider_tick_count_covers_the_range_inclusive() {
        assert_eq!(stepped_slider_ticks(10, 100, 10), 10);
        assert_eq!(stepped_slider_ticks(0, 10, 1), 11);
        assert_eq!(stepped_slider_ticks(13, 20, 1), 8);
        // Degenerate ranges still report at least two marks, or AppKit drops the stepping.
        assert_eq!(stepped_slider_ticks(50, 50, 10), 2);
        assert_eq!(stepped_slider_ticks(80, 10, 10), 2);
        // A zero or negative step must not divide by zero.
        assert_eq!(stepped_slider_ticks(0, 10, 0), 11);
    }

    /// The sidebar label is centred by its *inked* glyphs, not by its line box. This is the pure half
    /// of that fix, asserted against the real metrics of the control (`--smoke-settings-layout`
    /// provides the other half, on the live frames).
    ///
    /// The first case is the defect: centring the box alone (the old `(row_h - frame_h) / 2`) draws the
    /// ink low for the app's 14pt control font at a 1.4 line-height ratio, which is what read as a
    /// misaligned icon/label pair.
    ///
    /// The sidebar label is centred by its *inked* glyphs, not by its line box.
    ///
    /// This covers the pure half: the box-centred origin the label starts from, and the degenerate
    /// inputs that must not move it out of its row. The ink measurement itself and the shift it
    /// produces are asserted on the live view tree by `debug_validate_sidebar_ink_alignment`, which
    /// `--smoke-settings-layout` runs -- a unit test cannot render AppKit text meaningfully.
    ///
    /// The counter-example is the defect: centring the box alone was the shipped behaviour, and it is
    /// what left the ink ~1.7-2.9pt low. Any implementation whose origin for a taller-than-natural
    /// line box differs from the centred box would change the alignment this test pins.
    /// The geometry cache must be sensitive to every input that can move the resolved ink.
    ///
    /// Its whole purpose is to say "nothing that determines the frame changed", so a key that misses an
    /// input silently reuses a frame resolved under different conditions. The backing scale is the case
    /// that is easy to forget: the measurement reads a bitmap, so its result is quantised to the
    /// backing store, and a window moved between a 1x and a 2x display must resolve again rather than
    /// inherit the other display's answer. A label with no window yet reports scale 0, which must still
    /// be distinguishable from any attached pass.
    #[test]
    fn sidebar_label_geometry_cache_key_covers_the_backing_scale_and_identity() {
        // The cache resolves a hit with `c.key == key`, so comparing the key type *is* the production
        // decision. Asserting on a hand-written field-by-field comparison instead would let the real
        // filter drift from the test -- which it did: a version that ignored the backing scale passed
        // this test until it was made to exercise the equality the cache actually uses.
        let base = SidebarLabelGeometry {
            row_h: 40.0,
            width: 140.0,
            title: String::from("General Settings"),
            font_size: 14.0,
            backing_scale: 2.0,
        };
        // The same label resolved twice compares equal: this is what a cache hit depends on, and
        // putting a result field back into the key would break it (the cache would never hit).
        assert_eq!(base, base.clone());

        for (what, changed) in [
            (
                "backing scale",
                SidebarLabelGeometry {
                    backing_scale: 0.0,
                    ..base.clone()
                },
            ),
            (
                "backing scale 1x",
                SidebarLabelGeometry {
                    backing_scale: 1.0,
                    ..base.clone()
                },
            ),
            (
                "row height",
                SidebarLabelGeometry {
                    row_h: 44.0,
                    ..base.clone()
                },
            ),
            (
                "label width",
                SidebarLabelGeometry {
                    width: 160.0,
                    ..base.clone()
                },
            ),
            (
                "font size",
                SidebarLabelGeometry {
                    font_size: 20.0,
                    ..base.clone()
                },
            ),
            (
                "title",
                SidebarLabelGeometry {
                    title: String::from("關於"),
                    ..base.clone()
                },
            ),
        ] {
            assert_ne!(base, changed, "a different {what} must not hit the cache");
        }
    }

    /// The pixel-row -> parent-space conversion, asserted against independent expectations.
    ///
    /// This is the instrument that failed once: the correction and the assertion shared it, so both
    /// agreed while the screen disagreed. A flipped parent treated as y-up mirrors the ink span about
    /// the box; the assert below fails on exactly that, which is the counter-example this instrument
    /// needs to be a gate rather than a self-confirmation.
    #[test]
    fn pixel_rows_convert_to_parent_space_with_flippedness_and_half_pixels() {
        // A 40pt-tall parent at scale 2 -> 80 pixel rows. Ink occupies rows 20..39 inclusive, so its
        // pixel centre is (20 + 0.5 + 39 + 0.5) / 2 = 30 rows, i.e. 30 / 2 = 15pt from the top.
        let (top, bottom, ph, scale_y) = (20isize, 39isize, 80isize, 2.0);

        // Flipped (the sidebar button): y grows downward, so the span keeps that order.
        let (lo, hi) = pixel_rows_to_parent_span(top, bottom, ph, scale_y, 0.0, true);
        assert!((lo - 10.25).abs() < 1e-9, "flipped lo: got {lo}");
        assert!((hi - 19.75).abs() < 1e-9, "flipped hi: got {hi}");
        assert!(
            ((lo + hi) / 2.0 - 15.0).abs() < 1e-9,
            "flipped mid: got {}",
            (lo + hi) / 2.0
        );

        // Not flipped: the same rows mirror about the bitmap, so the ink sits 40-15 = 25pt from the top.
        let (lo2, hi2) = pixel_rows_to_parent_span(top, bottom, ph, scale_y, 0.0, false);
        assert!((lo2 - 20.25).abs() < 1e-9, "unflipped lo: got {lo2}");
        assert!((hi2 - 29.75).abs() < 1e-9, "unflipped hi: got {hi2}");
        assert!(
            ((lo2 + hi2) / 2.0 - 25.0).abs() < 1e-9,
            "unflipped mid: got {}",
            (lo2 + hi2) / 2.0
        );

        // THE COUNTER-EXAMPLE: the defect was converting a flipped parent as if it were y-up. That is
        // exactly the unflipped result, and it must differ from the flipped one by the mirror --
        // otherwise this test would pass on the broken implementation too.
        assert!(
            (lo2 - lo).abs() > 1.0,
            "ignoring flippedness must change the span; got {lo2} vs {lo}"
        );

        // A parent origin offsets the result without changing the span.
        let (lo3, hi3) = pixel_rows_to_parent_span(top, bottom, ph, scale_y, 100.0, true);
        assert!((lo3 - 110.25).abs() < 1e-9 && (hi3 - 119.75).abs() < 1e-9);

        // Scale 1: one pixel row is one point, and the half-pixel still applies.
        let (lo4, hi4) = pixel_rows_to_parent_span(3, 3, 10, 1.0, 0.0, true);
        assert!(
            (lo4 - 3.5).abs() < 1e-9 && (hi4 - 3.5).abs() < 1e-9,
            "single row: {lo4}..{hi4}"
        );
    }

    #[test]
    fn sidebar_label_frame_y_centres_the_box_and_survives_degenerate_metrics() {
        let row_h = 40.0;
        let frame_h = crate::theme::line_height(
            crate::theme::FONT_CONTROL,
            crate::theme::LINE_HEIGHT_BODY_RATIO,
        ); // 19.6, taller than the font's 16.49 natural line

        let box_centred = (row_h - frame_h) / 2.0;
        assert!((sidebar_label_frame_y(row_h, frame_h) - box_centred).abs() < 1e-9);
        // The real row leaves the label room above and below, which is what lets the ink correction
        // move it; a row no taller than the box has nothing to centre.
        assert!(box_centred > 0.0, "the real row must leave the label room");
        assert!(sidebar_label_frame_y(frame_h, frame_h).abs() < 1e-9);
        assert!(
            sidebar_label_frame_y(10.0, frame_h).abs() < 1e-9,
            "a row shorter than the box must not push the label down"
        );

        // Degenerate metrics must not place the label outside its row or produce a NaN origin.
        for (r, h) in [
            (row_h, 0.0),
            (row_h, -1.0),
            (row_h, f64::NAN),
            (row_h, f64::INFINITY),
            (f64::NAN, frame_h),
            (f64::INFINITY, frame_h),
        ] {
            let y = sidebar_label_frame_y(r, h);
            assert!(y.is_finite(), "degenerate metrics ({r}, {h}) produced {y}");
            assert!(
                (0.0..=row_h).contains(&y),
                "degenerate metrics ({r}, {h}) put the label at {y}"
            );
        }
    }

    #[test]
    fn slider_double_click_reset_only_applies_to_double_clicks_with_a_default() {
        // Only a real double-click with a registered default takes over; everything else goes to
        // NSSlider itself.
        assert!(slider_should_reset(2, true));
        assert!(!slider_should_reset(1, true));
        assert!(!slider_should_reset(3, true));
        assert!(!slider_should_reset(2, false));
        assert!(!slider_should_reset(0, false));
    }

    /// `SIDEBAR_HOVERED` caches a raw button address, so dropping it must NOT go through
    /// `clear_sidebar_hover` -- that one messages the stored button to reset its fill, which is
    /// precisely the freed object the teardown path must not touch.
    ///
    /// The sentinel below is not a real object. If `forget_sidebar_hover` regressed into
    /// messaging it, this test would trap in objc's receiver check instead of failing an
    /// assertion: that hard stop is the point, because it is the crash this guards.
    #[test]
    fn forget_sidebar_hover_drops_the_address_without_messaging_it() {
        const SENTINEL: usize = 0xDEAD_BEEF;
        SIDEBAR_HOVERED.store(SENTINEL, std::sync::atomic::Ordering::SeqCst);
        super::forget_sidebar_hover();
        assert_eq!(
            SIDEBAR_HOVERED.load(std::sync::atomic::Ordering::SeqCst),
            0,
            "the hovered address must not survive a content rebuild"
        );
    }

    /// Every `SettingsButtonRole` must round-trip: the fill `mouseExited` restores has to be
    /// exactly the role's own normal color, or the button stays tinted after the pointer leaves.
    /// This is the reverse direction of `button_roles_keep_normal_and_hover_semantics_distinct`,
    /// which only checks the forward `style()` mapping.
    #[test]
    fn action_button_exit_restores_every_role_normal_color() {
        use crate::settings::components::SettingsButtonRole;
        for palette in [
            crate::theme::ui_palette_for_mode(false),
            crate::theme::ui_palette_for_mode(true),
        ] {
            for role in [
                SettingsButtonRole::Action,
                SettingsButtonRole::Footer,
                SettingsButtonRole::Primary,
                SettingsButtonRole::Destructive,
            ] {
                let (normal, _text, tag) = role.style(palette);
                assert_eq!(
                    super::action_button_normal_color(tag, palette),
                    normal,
                    "{role:?} (tag {tag}) must restore its own normal color on mouse-exit"
                );
            }
        }
    }

    /// A hover fill that equals the normal color would make the button look inert; every role
    /// needs a visibly distinct hover in both palettes.
    #[test]
    fn action_button_hover_is_distinct_from_normal_for_every_role() {
        use crate::settings::components::SettingsButtonRole;
        for palette in [
            crate::theme::ui_palette_for_mode(false),
            crate::theme::ui_palette_for_mode(true),
        ] {
            for role in [
                SettingsButtonRole::Action,
                SettingsButtonRole::Footer,
                SettingsButtonRole::Primary,
                SettingsButtonRole::Destructive,
            ] {
                let (normal, _text, tag) = role.style(palette);
                let hover = super::action_button_hover_color(tag, palette);
                assert_ne!(
                    hover, normal,
                    "{role:?} (tag {tag}) hover {hover:#010X} equals its normal {normal:#010X}"
                );
            }
        }
    }

    /// The restore control that ends a page's document wears the page's ordinary control surface,
    /// the same one its sibling buttons use, and keeps it in both modes: the opaque footer surface
    /// is reserved for the window footer. Asserted against the `Action` role rather than the token
    /// name alone, so a role change that quietly swapped surfaces fails here.
    #[test]
    fn the_page_restore_control_uses_the_page_control_surface_in_both_modes() {
        use crate::settings::components::{page_restore_role, SettingsButtonRole};
        for dark in [false, true] {
            let palette = crate::theme::ui_palette_for_mode(dark);
            let mode = if dark { "dark" } else { "light" };
            assert_eq!(
                page_restore_role(),
                SettingsButtonRole::Action,
                "the page restore control must keep the page's control role"
            );
            let (normal, text, tag) = page_restore_role().style(palette);
            assert_eq!(
                normal, palette.field_bg,
                "{mode} mode: the page restore control must paint the field surface"
            );
            assert_eq!(tag, -3, "the Action role's hover tag");
            let (footer_normal, footer_text, _) = SettingsButtonRole::Footer.style(palette);
            assert_ne!(
                normal, footer_normal,
                "{mode} mode: the page restore control must not take the window footer's surface"
            );
            assert_eq!(text, footer_text, "both roles share the button text colour");
        }
    }

    /// Pins *which* hover token each role resolves to, not merely that it differs from its normal
    /// color. Distinctness alone is too weak: pointing a subtle field-family role at `accent` still
    /// differs from its normal, yet repaints the button in accent blue on hover.
    #[test]
    fn action_button_hover_uses_the_expected_token_per_role() {
        use crate::settings::components::SettingsButtonRole;
        for palette in [
            crate::theme::ui_palette_for_mode(false),
            crate::theme::ui_palette_for_mode(true),
        ] {
            // Roles with a dedicated hover token use it; the rest layer the generic `hover_bg`
            // tint over whatever surface their normal color provides. Field-family roles
            // deepen the same wash (`--field-hover`), so the wash stays on the card.
            let expected = [
                (SettingsButtonRole::Action, palette.field_hover),
                (SettingsButtonRole::Footer, palette.footer_button_hover),
                (SettingsButtonRole::Primary, palette.accent_hover),
                (SettingsButtonRole::Destructive, palette.destructive_hover),
            ];
            for (role, want) in expected {
                let (_normal, _text, tag) = role.style(palette);
                assert_eq!(
                    super::action_button_hover_color(tag, palette),
                    want,
                    "{role:?} (tag {tag}) resolved the wrong hover token"
                );
            }
        }
    }

    /// Smoke (GUI/AppKit): the default-value ivar round-trips and a real NSEvent double-click
    /// restores it. Requires a GUI session, hence #[ignore]; run with
    /// `cargo test -- --ignored slider_double_click_smoke`.
    // SMOKE_CELL=M1 -- read by scripts/smoke-runners.sh, which refuses a runner
    // without exactly one declaration. Builds a slider in-process and double-clicks it; no app, no window on screen, no capture.
    #[test]
    #[ignore]
    fn slider_double_click_smoke() {
        smoke_runner!("slider_double_click_smoke", 1, {
            unsafe {
                let slider =
                    super::make_stepped_slider(0.0, 0.0, 120.0, 20.0, 0, 10, 1, 7, Some(3.0));
                assert_eq!(super::slider_default_value(slider), Some(3.0));

                // A double-click (clickCount = 2) restores the default 3.
                let double = make_click_event(2);
                super::settings_slider_mouse_down(slider, sel!(mouseDown:), double);
                let value: f64 = msg_send![slider, doubleValue];
                assert_eq!(value, 3.0, "double-click must restore the default");

                // A single click still goes to NSSlider (the value is untouched; with no window the
                // superclass simply does not track anything).
                let _: () = msg_send![slider, setDoubleValue: 7.0f64];
                let single = make_click_event(1);
                super::settings_slider_mouse_down(slider, sel!(mouseDown:), single);
                let value: f64 = msg_send![slider, doubleValue];
                assert_eq!(value, 7.0, "a single click must not reset");

                // The NSEvents come from a factory method (+0, autoreleased) and must not be released
                // manually; a test has no autorelease pool, and this one-off leak is irrelevant.
                release_obj(slider);
            }
        });
    }

    /// Smoke (GUI/AppKit): a stepped slider's own value only ever rests on a whole step. That is
    /// the property that makes the knob, the readout and the persisted field agree without any
    /// post-hoc correction: all three read this one control's value.
    // SMOKE_CELL=M1 -- read by scripts/smoke-runners.sh, which refuses a runner
    // without exactly one declaration. Asserts the stepped slider's value arithmetic in-process; no app or window.
    #[test]
    #[ignore]
    fn stepped_slider_rests_on_whole_steps_smoke() {
        smoke_runner!("stepped_slider_rests_on_whole_steps_smoke", 1, {
            unsafe {
                let slider =
                    super::make_stepped_slider(0.0, 0.0, 120.0, 20.0, 10, 100, 10, 50, None);
                let allows: bool = msg_send![slider, allowsTickMarkValuesOnly];
                assert!(allows, "the control must enforce its own steps");
                for probe in [55.0f64, 61.0, 99.0, 10.0, 100.0] {
                    let _: () = msg_send![slider, setDoubleValue: probe];
                    let value: f64 = msg_send![slider, doubleValue];
                    assert!(
                        (value - value.round()).abs() < 1e-9 && (value as i64) % 10 == 0,
                        "a probe of {probe} left the control on {value}, not a whole step"
                    );
                    // The nearest step, not the value the probe asked for: that also rules out a
                    // control that silently ignored the write and stayed where it was.
                    assert!(
                        (value - probe).abs() <= 5.0 + 1e-9,
                        "a probe of {probe} snapped to {value}, further than half a step away"
                    );
                }
                release_obj(slider);
            }
        });
    }

    /// Build a left-mouse-down event (with the given clickCount) for the smoke test to feed into
    /// mouseDown:.
    unsafe fn make_click_event(click_count: isize) -> *mut AnyObject {
        msg_send![
            class!(NSEvent),
            mouseEventWithType: 1isize, // NSEventTypeLeftMouseDown
            location: objc2_foundation::NSPoint::new(0.0, 0.0),
            modifierFlags: 0u64,
            timestamp: 0.0f64,
            windowNumber: 0isize,
            context: std::ptr::null_mut::<AnyObject>(),
            eventNumber: 0isize,
            clickCount: click_count,
            pressure: 1.0f32,
        ]
    }

    #[test]
    fn label_width_follows_control_leading_edge() {
        assert_eq!(derived_label_width(319.0, 16.0, 16.0), 287.0);
        assert_eq!(derived_label_width(20.0, 16.0, 16.0), 1.0);
    }

    // SMOKE_CELL=M1 -- read by scripts/smoke-runners.sh, which refuses a runner
    // without exactly one declaration. Asserts switch hit-test and focus-ring geometry in-process; no app or window.
    #[test]
    #[ignore]
    fn switch_hit_test_and_focus_ring_smoke() {
        smoke_runner!("switch_hit_test_and_focus_ring_smoke", 6, {
            unsafe {
                // Switch hit-test: the padded click rect answers, points outside it do not.
                let sw = super::make_switch(200.0, 0.0, 52.0, false);
                let inside: *mut AnyObject = msg_send![sw, hitTest: NSPoint::new(1.0, 1.0)];
                assert_eq!(
                    inside, sw,
                    "a click inside the padded hit rect must reach the switch"
                );
                let outside: *mut AnyObject = msg_send![sw, hitTest: NSPoint::new(-200.0, -200.0)];
                assert!(
                    outside.is_null(),
                    "a click far outside must miss the switch"
                );
                release_obj(sw);

                // The click-echo regression: the in-place config refresh re-writes the clicked
                // switch through set_switch_state_immediate inside the same runloop turn, and that
                // used to call removeAllAnimations unconditionally -- killing the animations the
                // click had just started, so the knob jumped with no animation. An echo (state
                // already matches) must leave running animations alone; a real change must still
                // clear them. A test-owned animation with a fixed key stands in for the spring:
                // the production spring depends on the system's Reduce Motion setting, which a
                // gate must not read as a failure.
                let sw = super::make_switch(200.0, 0.0, 52.0, false);
                let knob = super::html_switch_knob(sw);
                assert!(!knob.is_null(), "the switch must have its knob layer");
                // Land the switch ON first (a real change, free to clear), then install the
                // test-owned animation, so the echo below starts from an animated ON switch --
                // exactly the state a click leaves behind when the refresh echoes it back.
                super::set_switch_state_immediate(sw, true);
                let key = crate::ffi::make_nsstring("test-echo-guard");
                let animation: *mut AnyObject = msg_send![class!(CABasicAnimation), animation];
                let _: () = msg_send![knob, addAnimation: animation, forKey: key];
                crate::ffi::CFRelease(key as *const c_void);
                unsafe fn has_animations(knob: *mut AnyObject) -> bool {
                    let keys: *mut AnyObject = msg_send![knob, animationKeys];
                    !keys.is_null() && {
                        let count: usize = msg_send![keys, count];
                        count > 0
                    }
                }
                assert!(has_animations(knob), "the test animation must be installed");
                super::set_switch_state_immediate(sw, true);
                assert!(
                    has_animations(knob),
                    "a same-state write (the click echo) must not kill running animations"
                );
                super::set_switch_state_immediate(sw, false);
                assert!(
                    !has_animations(knob),
                    "a real state change must still settle the switch immediately"
                );
                release_obj(sw);

                // Select focus: become/resignFirstResponder run the super call and must not crash. The
                // open/close focus behavior needs a real window on the AppKit main thread, so it is
                // asserted by the in-app settings smoke (`--smoke-settings-layout`); creating a window
                // here throws, because this test thread is not the main thread.
                let popup = super::make_popup(
                    crate::settings::select::SelectOwner::SettingsPage,
                    0.0,
                    0.0,
                    200.0,
                    32.0,
                    &["A", "B"],
                    0,
                );
                let _: bool = msg_send![popup, becomeFirstResponder];
                let _: bool = msg_send![popup, resignFirstResponder];
                release_obj(popup);

                // Switch focus: the 2pt accent ring is drawn on the track layer while focused.
                let sw = super::make_switch(200.0, 0.0, 52.0, false);
                let layer: *mut AnyObject = msg_send![sw, layer];
                let _: bool = msg_send![sw, becomeFirstResponder];
                let focused_width: f64 = msg_send![layer, borderWidth];
                assert_eq!(
                    focused_width, 2.0,
                    "switch focus must draw the 2pt inset ring"
                );
                let _: bool = msg_send![sw, resignFirstResponder];
                let idle_width: f64 = msg_send![layer, borderWidth];
                assert_eq!(idle_width, 0.0, "switch blur must clear the ring");
                release_obj(sw);

                // Action-button focus: idle 1pt card_border swaps to the 2pt accent ring and back.
                let button = super::SettingsButton::action(
                    NSRect::new(NSPoint::new(0.0, 0.0), NSSize::new(120.0, 32.0)),
                    "OK",
                    std::ptr::null_mut(),
                    sel!(noop:),
                    super::SettingsButtonRole::Action,
                );
                let layer: *mut AnyObject = msg_send![button, layer];
                let idle_before: f64 = msg_send![layer, borderWidth];
                assert_eq!(idle_before, 1.0);
                let _: bool = msg_send![button, becomeFirstResponder];
                let focused_width: f64 = msg_send![layer, borderWidth];
                assert_eq!(
                    focused_width, 2.0,
                    "button focus must draw the 2pt inset ring"
                );
                let _: bool = msg_send![button, resignFirstResponder];
                let idle_after: f64 = msg_send![layer, borderWidth];
                assert_eq!(idle_after, 1.0, "button blur must restore the idle border");
                release_obj(button);

                // Text-field focus ring: the shared delegate toggles the 2pt accent border.
                let field = super::make_text_input(0.0, 0.0, 200.0, 32.0, "x");
                let name = crate::ffi::make_nsstring("NSControlTextDidBeginEditingNotification");
                let note: *mut AnyObject = msg_send![
                    class!(NSNotification),
                    notificationWithName: name,
                    object: field
                ];
                crate::ffi::CFRelease(name as *const c_void);
                let delegate: *mut AnyObject = msg_send![field, delegate];
                assert!(
                    !delegate.is_null(),
                    "the field must have the focus-ring delegate"
                );
                let _: () = msg_send![delegate, controlTextDidBeginEditing: note];
                let layer: *mut AnyObject = msg_send![field, layer];
                let focused_width: f64 = msg_send![layer, borderWidth];
                assert_eq!(focused_width, 2.0, "focus must draw the 2pt inset ring");
                let _: () = msg_send![delegate, controlTextDidEndEditing: note];
                let idle_width: f64 = msg_send![layer, borderWidth];
                assert_eq!(idle_width, 0.0, "losing focus must clear the ring");
                release_obj(field);
            }
        });
    }

    #[test]
    fn switch_pill_radii_fit_their_layer_bounds() {
        assert_eq!(html_switch_track_radius(), HTML_SWITCH_H / 2.0);
        assert_eq!(html_switch_knob_radius(), HTML_SWITCH_KNOB_D / 2.0);
    }

    #[test]
    fn switch_hit_target_meets_the_documented_minimum_size() {
        // The visible track stays 38x22 (design-style §9); the click target is padded to at
        // least 28x28 (§10) and stays centred on the track.
        let track = NSRect::new(
            NSPoint::new(0.0, 0.0),
            NSSize::new(HTML_SWITCH_W, HTML_SWITCH_H),
        );
        let hit = switch_hit_bounds(track);
        assert!(hit.size.width >= 28.0 && hit.size.height >= 28.0);
        assert_eq!(hit.size.width, HTML_SWITCH_W);
        assert_eq!(hit.origin.x, track.origin.x);
        assert_eq!(hit.origin.y, (HTML_SWITCH_H - hit.size.height) / 2.0);
    }

    #[test]
    fn switch_hit_target_never_shrinks_a_larger_track() {
        let track = NSRect::new(NSPoint::new(4.0, 8.0), NSSize::new(40.0, 30.0));
        assert_eq!(switch_hit_bounds(track), track);
    }

    #[test]
    fn switch_keeps_its_original_spring_and_press_timings() {
        assert_eq!(super::html_switch_spring_duration(0.1), 0.18);
        assert_eq!(super::html_switch_spring_duration(0.31), 0.31);
        assert_eq!(super::HTML_SWITCH_PRESS_DURATION, 0.22);
    }

    #[test]
    fn text_field_editor_vertical_inset_tracks_the_cell_draw_rect() {
        for (height, expected) in [(32.0, 7.0), (34.0, 8.0), (40.0, 11.0)] {
            let bounds = NSRect::new(NSPoint::new(0.0, 0.0), NSSize::new(200.0, height));
            assert_eq!(
                super::centered_text_field_editor_vertical_inset(bounds),
                expected
            );
        }
    }

    #[test]
    fn layout_rect_predicates_catch_crossing_rows_and_escape() {
        let page = NSRect::new(NSPoint::new(0.0, 0.0), NSSize::new(400.0, 300.0));
        let first = NSRect::new(NSPoint::new(20.0, 100.0), NSSize::new(160.0, 34.0));
        let second = NSRect::new(NSPoint::new(20.0, 130.0), NSSize::new(160.0, 34.0));
        let outside = NSRect::new(NSPoint::new(20.0, 280.0), NSSize::new(160.0, 34.0));
        assert!(rects_overlap(first, second, 0.5));
        assert!(!rects_overlap(first, outside, 0.5));
        assert!(rect_inside(page, first, 0.0));
        assert!(!rect_inside(page, outside, 0.0));
    }

    /// The row-hit-target exemption is containment, not a blanket pass.
    ///
    /// A target may be exempt against views it contains (its own row's controls) and must not be
    /// exempt against views it does not (an unrelated control that merely overlaps it). The first
    /// version skipped the pair whenever either side carried the marker, which excused both.
    ///
    #[test]
    fn row_divider_runs_full_bleed_across_its_card() {
        let card = NSRect::new(NSPoint::new(12.0, 0.0), NSSize::new(520.0, 300.0));
        let y = 124.0;
        let divider = super::settings_row_separator_frame(card.origin.x, y, card.size.width);
        assert_eq!(divider.origin.x, card.origin.x);
        assert_eq!(divider.origin.y, y);
        assert_eq!(divider.size.width, card.size.width);
        assert_eq!(
            divider.origin.x + divider.size.width,
            card.origin.x + card.size.width
        );
    }

    #[test]
    fn sidebar_hover_uses_the_semantic_palette_role() {
        for palette in [
            crate::theme::ui_palette_for_mode(false),
            crate::theme::ui_palette_for_mode(true),
        ] {
            assert_eq!(sidebar_hover_fill(palette), palette.hover_bg);
        }
    }
    #[test]
    fn a_section_header_must_use_the_secondary_ink_and_no_tracking() {
        let secondary = [0.31, 0.30, 0.28, 1.0];
        let muted = [0.42, 0.41, 0.38, 1.0];
        assert!(super::section_header_style_matches(
            secondary, secondary, None
        ));
        assert!(super::section_header_style_matches(
            secondary,
            secondary,
            Some(0.0)
        ));
        // Counter-examples: each of the old implementation's two deviations fails on its own.
        assert!(!super::section_header_style_matches(muted, secondary, None));
        assert!(!super::section_header_style_matches(
            secondary,
            secondary,
            Some(0.44)
        ));
    }

    #[test]
    fn an_attributed_foreground_overrides_the_control_ink() {
        let secondary = [0.31, 0.30, 0.28, 1.0];
        let muted = [0.42, 0.41, 0.38, 1.0];
        // The control's textColor is right, but an attributed foreground is what renders; with
        // the wrong one the header check must still fail.
        assert_eq!(super::rendered_header_ink(secondary, Some(muted)), muted);
        assert!(!super::section_header_style_matches(
            super::rendered_header_ink(secondary, Some(muted)),
            secondary,
            None
        ));
    }

    /// The hover zone is not the only tracking area a settings view can carry: `SettingsTooltip`
    /// attaches a disabled-hint area with its own owner and keeps the address in a registry. A
    /// geometry change (a page scroll calls `updateTrackingAreas`) used to remove *every* area and
    /// rebuild only the hover one -- the hint area was released while the registry still named it,
    /// and the next mapping-row rebuild messaged freed memory (2026-12-11 EXC_BAD_ACCESS). The
    /// rebuild may remove only areas whose owner is the view itself.
    #[test]
    fn a_hover_rebuild_keeps_foreign_tracking_areas() {
        let source = include_str!("widgets.rs");
        let helper = source
            .find("unsafe fn remove_own_tracking_areas(")
            .expect("the owned-area filter exists");
        let helper = &source[helper..];
        let helper = &helper[..helper.find("\n}\n").unwrap_or(helper.len())];
        assert!(
            helper.contains("if owner == view"),
            "the filter must compare the area's owner with the view: {helper}"
        );
        for caller in [
            "fn html_action_button_update_tracking_areas(",
            "fn refresh_settings_button_tracking(",
        ] {
            let start = source.find(caller).expect("the rebuild exists");
            let body = &source[start..];
            let body = &body[..body.find("\n}\n").unwrap_or(body.len())];
            assert!(
                body.contains("remove_own_tracking_areas("),
                "{caller} must go through the owned-area filter"
            );
            assert!(
                !body.contains("removeTrackingArea: area]"),
                "{caller} must not remove every tracking area in a loop"
            );
        }
    }
}
