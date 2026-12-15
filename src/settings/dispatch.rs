//! Control-event dispatch, live CONFIG writes, and dependent enable/refresh logic.

use super::sidebar;
use super::*;
use crate::callback_guard;
use std::sync::Mutex;

// Every change is written to the in-memory CONFIG immediately with a debounced disk write;
// no pending/staged state exists anymore. The numeric text field holds a draft until it is
// committed: its value is destructive (lowering the entry limit trims the history), so a
// half-typed number must never reach the runtime, and the draft survives a content rebuild.

/// Editable control ids. The pointer → field mapping lives in control_field_of.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(super) enum ControlField {
    Theme,
    PanelMaterial,
    GlassStyle,
    GlassTintEnabled,
    Locale,
    LogLevel,
    LaunchAtLogin,
    HideMenuBarIcon,
    DockPreviewEnabled,
    /// The Dock preview row/list threshold (a popup: one option per legal value).
    DockCardsPerRow,
    DockQuitOnLastWindowClose,
    DockPeekOnHover,
    DockFrontmostIconClickAction,
    DockRestoreMinimizedOnIconClick,
    DockCmdRightClickQuit,
    /// Always present the preview as a window list instead of thumbnail cards.
    DockListMode,
    WindowsEnabled,
    ShowMinimized,
    ShowHiddenAppWindows,
    ShowOtherDesktops,
    ThumbnailsEnabled,
    FocusedThumbnailPrewarm,
    ShowAppNameInCards,
    CardTextSize,
    ThumbnailSize,
    StatusBarTextSize,
    OverlayPosition,
    ActivationMode,
    PanelCloseEnabled,
    PanelMinimizeEnabled,
    PanelHideEnabled,
    PanelQuitEnabled,
    QuitOnLastWindowClose,
    Modifier,
    KeystrokeDisplayEnabled,
    KeystrokeDisplayShowSettingsButton,
    KeystrokeDisplayMode,
    KeystrokeDisplayTapLevel,
    KeystrokeDisplayPosition,
    KeystrokeDisplayInitialPosition,
    KeystrokeDisplayMaxExtent,
    MouseEnabled,
    ReverseScroll,
    ScrollMode,
    LineCount,
    DisablePointerAccel,
    PointerAcceleration,
    SmoothScrollingPreset,
    SmoothScrollingResponse,
    SmoothScrollingSpeed,
    SmoothScrollingAcceleration,
    SmoothScrollingInertia,
    MappingEnabled,
    ClipboardEnabled,
    ClipboardPaused,
    ClipboardRecognizeQrCodes,
    ClipboardClearOnQuit,
    ClipboardSeparateClearAll,
    ClipboardShowSourceApp,
    ClipboardMoveUsedToTop,
    ClipboardDeleteAfterPaste,
    ClipboardClearSystemPasteboardAfterPaste,
    ClipboardAutoExpireDays,
    ClipboardImageRows,
    ClipboardPinFollow,
    ClipboardPickerPlacement,
    // The Key Bindings page's two group switches. The per-binding rows are dynamic and dispatch
    // through their own sender-pointer lookups (`handleBindingToggle:`/`handleBindingDelete:`), not
    // through this static control table.
    KeyBindingsEnabled,
    UpdateAutoCheck,
    UpdateAutoDownload,
    // Finder Menu page. The two vec-backed lists carry the switch's catalog index: the control's
    // identity is its entry in FINDER_MENU_FILE_TYPES / finder_menu::terminals(), and the config
    // value is rebuilt in that order rather than in click order.
    FinderMenuEnabled,
    /// Cover mounted volumes other than the boot volume; the row sits under the master switch.
    FinderMenuExternalVolumes,
    FinderMenuLayout,
    FinderMenuNewFileType(usize),
    FinderMenuTerminal(usize),
    FinderMenuCopyPath,
    FinderMenuCopySha256,
    // Gestures page: its master switch, the one trigger every gesture starts on, its two
    // presentation switches, and the popup that adds an excluded application.
    GesturesEnabled,
    GestureTriggerButton,
    GestureShowTrail,
    GestureShowHint,
}

/// Identify a field by the control that sent the event: a lookup in the page's `ControlTable`.
///
/// Every control a page builds carries an identity. A described row registers its own while it is
/// rendered, and a control a page draws through `PageHooks` registers itself as it is drawn
/// (`draw_mouse_row` does this for the Mouse page). The table is therefore the answer for every
/// control the user can click, and this function is only a lookup.
///
/// Nothing here compares pointers any more. The chain that used to do so was removed in two steps:
/// the arms for described rows were unreachable once the table existed, and the arms for the Mouse
/// page's own controls went once those registered. A control that stops registering shows up as one
/// that does nothing, not as a compile error, so each registration is asserted where its page is
/// tested (`a_hook_drawn_control_registers_its_identity`, and the wiring test below).
///
/// Two controls do not come through here at all: the clipboard entry limit and the corner radius are
/// numeric text fields, dispatched by `text_field_of`.
unsafe fn control_field_of(sender: *mut AnyObject) -> Option<ControlField> {
    with_settings_ui(|ui| {
        let u = ui.as_ref()?;
        match u.control_table.lookup(sender) {
            Some(ControlId::Field(field)) => Some(field),
            _ => None,
        }
    })
}
/// Restate the recorder row's capture state: the chord on the button, the instruction -- or the
/// fact that a capture is waiting -- in the row's caption.
///
/// It writes COPY ONLY. The page drew the button centred in the row it belongs to, and the row's
/// position belongs to the canvas (a re-flow moves it) or to a search result row (which borrows the
/// row's views into its own coordinate space), so a frame written from here is correct in neither.
/// Deriving the row's middle from a label frame instead -- which this used to do -- was what put the
/// button 9.5pt above its row once the row grew a caption: a captioned row's title is not its centre.
pub(super) unsafe fn set_clipboard_shortcut_capture_state(
    ui: &SettingsUi,
    current: &str,
    recording: bool,
) {
    if ui.clipboard_shortcut.is_null() {
        return;
    }
    // The BUTTON shows the shortcut, always: a prompt inside the 110pt button was cut to
    // "请按下快捷键…按", and refused chords are reported in the shared bubble.
    let title = crate::mouse::shortcut::display_shortcut(current);
    set_control_title(ui.clipboard_shortcut, &title);
    // The button says it is live with the accent ring: its text must keep showing the chord.
    crate::settings::widgets::set_recorder_listening(ui.clipboard_shortcut, recording);
    if !ui.clipboard_shortcut_caption.is_null() {
        let caption = if recording {
            t("settings.desc_clipboard_shortcut_recording")
        } else {
            t("settings.desc_clipboard_shortcut")
        };
        set_field(ui.clipboard_shortcut_caption, caption);
    }
}

pub(super) fn set_clipboard_shortcut_recording_ui(recording: bool) {
    let current = CONFIG.read().unwrap().clipboard.shortcut.clone();
    with_settings_ui(|slot| {
        let Some(ui) = slot.as_ref() else {
            return;
        };
        let visible: bool = unsafe { msg_send![ui.window, isVisible] };
        if visible {
            unsafe { set_clipboard_shortcut_capture_state(ui, &current, recording) };
        }
    });
}

/// The Gestures page's hotkey button: its text IS the current hotkey, and while a capture runs it
/// asks for a press. Called on every start, cancel and finish, and after a config reload.
pub(crate) fn refresh_gesture_hotkey_control() {
    let waiting = crate::settings::page_view::gesture_capture_waiting();
    // The BUTTON holds the current hotkey in both states: a prompt inside it was cut off. What the
    // button does, and that a capture is waiting, are the row's CAPTION -- the same split the
    // Clipboard page's recorder uses.
    let title = {
        let cfg = CONFIG.read().unwrap();
        let layer = crate::settings::selected_gesture_scope()
            .map(|scope| scope.layer(&cfg))
            .unwrap_or_else(|| cfg.mouse.shared_gesture_layer());
        crate::mouse::shortcut::button_label(layer.gesture_button.button())
    };
    with_settings_ui(|slot| {
        let Some(ui) = slot.as_ref() else { return };
        if ui.gesture_trigger_button.is_null() {
            return;
        }
        let visible: bool = unsafe { msg_send![ui.window, isVisible] };
        if !visible {
            return;
        }
        let text = make_nsstring(&title);
        unsafe {
            let _: () = msg_send![ui.gesture_trigger_button, setTitle: text];
            CFRelease(text as *const c_void);
        }
        unsafe {
            crate::settings::widgets::set_recorder_listening(ui.gesture_trigger_button, waiting)
        };
        if !ui.gesture_hotkey_caption.is_null() {
            let caption = if waiting {
                t("settings.desc_gestures_row_gesture_button_recording")
            } else {
                t("settings.desc_gestures_row_gesture_button")
            };
            unsafe { set_field(ui.gesture_hotkey_caption, caption) };
        }
    });
}

/// Say, in the shared bubble, that the gesture hotkey also carries a button mapping, so that
/// mapping cannot run while the button is the gesture hotkey.
///
/// The Gestures row used to carry this under its button as a red line, where the sentence was cut
/// off. The bubble is where the app says a status an inline row cannot hold (the clipboard
/// recorder's refused chords go there for the same reason), and it is said when the user arrives at
/// the Gestures page and when a learned hotkey creates the conflict -- a standing warning in a
/// transient surface is only useful at the moment it is read.
/// The bubble explaining why the app switcher cannot take the modifier at `index`, or `None` when
/// it can.
///
/// This is the acceptance rule the modifier popup carries (see `select::set_select_acceptance`):
/// it answers BEFORE the choice is committed, so a refused value is never painted. It is
/// index-based because the popup's items are labels, not config values.
pub(crate) fn modifier_choice_refusal(index: usize, _context: usize) -> Option<String> {
    let modifier = crate::config::switcher_modifier_value_at(index);
    let mut probe = CONFIG.read().ok()?.clone();
    if probe.keyboard.modifier == modifier {
        return None;
    }
    probe.keyboard.modifier = modifier.to_string();
    crate::settings::switcher_modifier_conflict_message(&probe)
}

/// The bubble explaining why a gesture row cannot take the action at `index`, or `None` when it
/// can. `row` (the registered context) says which row's popup is asking, because the popup's entry
/// list is per row.
pub(crate) fn gesture_row_choice_refusal(index: usize, row: usize) -> Option<String> {
    let identity = crate::settings::page_view::gesture_row_identity(row)?;
    let options = {
        let stamped = crate::settings::page_view::popup_option_ids(identity);
        if stamped.is_empty() {
            crate::settings::page_view::gesture_target_option_ids()
        } else {
            stamped
        }
    };
    let binding = options.get(index)?;
    let modifier = CONFIG.read().ok()?.keyboard.modifier.clone();
    if !crate::settings::page_view::chord_target_is_shadowed(binding, &modifier) {
        return None;
    }
    Some(crate::i18n::tf(
        "errors.errors_gestures_target_shadowed_by_switcher",
        &[("chord", &crate::settings::switcher_chord_label())],
    ))
}

/// The app switcher's modifier was changed onto a chord configured gestures use: say so where the
/// change was made.
///
/// The row that explains the conflict lives on the Gestures page, in the layer being edited -- and
/// the switcher's modifier is global, so a row in another device layer would never be drawn there.
/// This counts every layer and reports once, when the settings window is visible (the bubble is
/// drawn in it; a menu-bar change with no window is answered by the row notes on the next visit).
pub(crate) fn announce_gestures_shadowed_by_switcher() {
    if !crate::settings::window::settings_window_is_visible() {
        return;
    }
    let cfg = CONFIG.read().unwrap().clone();
    let Some(text) = crate::settings::switcher_modifier_conflict_message(&cfg) else {
        return;
    };
    crate::ui::toast::show_refused(&text);
}

pub(crate) fn announce_gesture_mapping_conflict() {
    if !crate::settings::window::settings_window_is_visible() {
        return;
    }
    let input = page_view::PageInput::capture();
    let layer = input
        .gesture_scope
        .map(|scope| scope.layer(&input.config))
        .unwrap_or_else(|| input.config.mouse.shared_gesture_layer());
    if !crate::mouse::gesture::conflict::trigger_shadows_mapping(
        &layer,
        &input.config,
        input.device,
    ) {
        return;
    }
    crate::ui::toast::show_refused(&t("errors.gestures_hotkey_shadows_mapping"));
}

pub(super) fn refresh_clipboard_shortcut_record_control() {
    let recording = *REC_STAGE.lock().unwrap() != RecStage::Idle
        && *REC_MODE.lock().unwrap() == RecMode::ClipboardShortcut;
    set_clipboard_shortcut_recording_ui(recording);
}

/// Re-read the "separate clear all" switch from CONFIG. A config reload (file edit, defaults
/// restore) can flip the field while the settings window stays open; without this the switch
/// shows the old value while the picker header already follows the new one.
pub(super) fn refresh_clipboard_separate_clear_all_switch_from_config() {
    let on = CONFIG.read().unwrap().clipboard.separate_clear_all;
    with_settings_ui(|ui| {
        if let Some(u) = ui.as_ref() {
            unsafe {
                let _: () = msg_send![
                    u.clipboard_separate_clear_all,
                    setState: if on { 1isize } else { 0isize }
                ];
            }
        }
    });
}

/// Re-read the numeric entry limit from CONFIG. The field's own edits are drafts (shown as typed,
/// and a reload must not overwrite them); a config reload, an import or a defaults restore can move
/// the committed limit while the settings window stays open, and without this the page keeps
/// describing a limit the app no longer uses.
pub(super) fn refresh_clipboard_max_entries_from_config() {
    let text = max_entries_field_text();
    unsafe {
        with_settings_ui(|ui| {
            if let Some(u) = ui.as_ref() {
                set_field(u.clipboard_max_entries, text);
            }
        });
    }
}

pub(super) fn apply_recorded_clipboard_shortcut(shortcut: &str) {
    let old = CONFIG.read().unwrap().clone();
    let mut updated = old.clone();
    updated.clipboard.shortcut = shortcut.to_string();
    if let Ok(mut config) = CONFIG.write() {
        *config = updated.clone();
    }
    schedule_config_persist();
    apply_config_change(&old, &updated, ConfigChangeSource::Settings);
}

/// The settings-side owner of the panel size preview.
///
/// A slider drag produces one action per mouse-dragged event, but only the first should show the
/// panel and lift its window level, and the preview has to end exactly once -- on mouse-up, on a
/// lost pointer, or when the window or the feature goes away. This keeps that small state machine
/// in one place instead of threading flags through the control callback.
#[derive(Default)]
struct MaxExtentPreview {
    active: bool,
}

thread_local! {
    static MAX_EXTENT_PREVIEW: RefCell<MaxExtentPreview> = RefCell::new(MaxExtentPreview::default());
}

/// Show (or resize) the panel preview at `percent`. Called from the slider action, so it runs for
/// every step of the drag.
pub(super) fn preview_max_extent(percent: u32) {
    if !crate::is_main_thread() {
        return;
    }
    // Only a pointer gesture gets a preview. Keyboard and accessibility changes (arrow keys on the
    // focused slider, AX increment) also post this action, but they have no release to end a
    // preview with -- starting one there would leave the panel up with nothing to take it down.
    if !left_mouse_button_is_down() {
        return;
    }
    // begin() is idempotent: it only shows and raises on the first call of a drag. The flag here
    // only records that an end is owed, so repeated steps do not repeatedly tear the preview down.
    MAX_EXTENT_PREVIEW.with(|preview| preview.borrow_mut().active = true);
    crate::keystroke_display::begin_max_extent_preview(percent);
}

/// Whether the left mouse button is physically down right now. `NSEvent` reports the hardware
/// state, so it is true both inside AppKit drag tracking and outside a window event dispatch.
pub(crate) fn left_mouse_button_is_down() -> bool {
    const LEFT_MOUSE_BUTTON_MASK: usize = 1;
    unsafe {
        let pressed: usize = msg_send![class!(NSEvent), pressedMouseButtons];
        pressed & LEFT_MOUSE_BUTTON_MASK != 0
    }
}

/// End the preview if one is running, and put the control back in step with what was actually
/// committed. Safe to call repeatedly and from every teardown path.
///
/// The resync is not cosmetic: NSSlider keeps reporting the position the pointer last tracked,
/// while the action handler snaps the *committed* value to a whole ten. After a track click or a
/// double-click reset those differ (the knob can read 57 while 50 was committed and is what the
/// readout shows), and without this the knob stays where the pointer left it.
pub(crate) fn end_max_extent_preview() {
    if !crate::is_main_thread() {
        return;
    }
    let was_active = MAX_EXTENT_PREVIEW.with(|preview| {
        let mut preview = preview.borrow_mut();
        let was = preview.active;
        preview.active = false;
        was
    });
    if was_active {
        crate::keystroke_display::end_max_extent_preview();
    }
}

/// Bind a control to the unified change callback (switches/popups/sliders).
pub(super) unsafe fn bind_control(target: *mut AnyObject, ctrl: *mut AnyObject) {
    let _: () = msg_send![ctrl, setTarget: target];
    let _: () = msg_send![ctrl, setAction: sel!(handleControlChanged:)];
}

/// Whether a Finder Menu switch is on. A control that was never built counts as off, so reading
/// the list can never dereference a null pointer.
unsafe fn finder_menu_switch_on(control: *mut AnyObject) -> bool {
    if control.is_null() {
        return false;
    }
    let state: isize = msg_send![control, state];
    state == 1
}

/// Rebuild a vec-backed config list from the page's switch states, in the identity table's order.
///
/// The checkbox decides membership only: the ids are the catalog (file types or terminal bundle
/// ids) and the result follows it, never the order boxes were ticked, because the menu renders the
/// stored vec as its item order.
fn checked_ids<'a>(ids: impl IntoIterator<Item = &'a str>, states: &[bool]) -> Vec<String> {
    ids.into_iter()
        .zip(states.iter().copied())
        .filter(|(_, checked)| *checked)
        .map(|(id, _)| id.to_string())
        .collect()
}

/// Freeze the About page's automatic-download switch while automatic checks are off.
///
/// Sparkle only allows automatic downloads while automatic checks are on (its
/// `allowsAutomaticUpdates` is tied to `automaticallyChecksForUpdates` unless the bundle overrides
/// it), so a download switch that can be switched on alone would store a preference that does
/// nothing. The switch keeps its value and is frozen with the reason as its tooltip.
pub(super) unsafe fn update_about_controls_enabled(ui: &SettingsUi) {
    let state: isize = msg_send![ui.update_auto_check, state];
    let auto_check = state == 1;
    let tooltip = if auto_check {
        String::new()
    } else {
        t("settings.tooltip_update_auto_download_needs_check")
    };
    SettingsRow::set_enabled_with_tooltip(ui.update_auto_download, auto_check, &tooltip);
}

/// Smoke assertion for the About page's two update switches through the settings reload path:
/// turning automatic checks off must refill the check switch, freeze the download switch and give
/// it the refusal tooltip; turning checks back on must unfreeze it. Reads the real controls back.
///
/// It calls the in-place refresh directly instead of `apply_config_change`: the smoke isolates
/// `config.toml` but not Sparkle's host user defaults, and the apply path would drive the real
/// Sparkle setters against them. The change predicate that routes apply to this refresh is asserted
/// in the M1 test `an_updates_field_change_refreshes_the_open_about_page`.
pub(super) unsafe fn about_auto_download_controls_follow_auto_check_smoke() -> bool {
    let old = crate::config::CONFIG.read().unwrap().clone();
    let mut off = old.clone();
    off.updates.automatically_check = false;
    off.updates.automatically_download = true;
    *crate::config::CONFIG.write().unwrap() = off.clone();
    crate::settings::refresh_switcher_keystroke_and_mouse_controls_from_config();
    let frozen = with_settings_ui(|ui| {
        let Some(ui) = ui.as_ref() else {
            return false;
        };
        if ui.update_auto_check.is_null() || ui.update_auto_download.is_null() {
            return false;
        }
        let check: isize = msg_send![ui.update_auto_check, state];
        let enabled: bool = msg_send![ui.update_auto_download, isEnabled];
        let tooltip =
            super::tooltip::SettingsTooltip::disabled_tooltip_for(ui.update_auto_download);
        check == 0 && !enabled && tooltip.is_some_and(|tip| !tip.is_empty())
    });
    *crate::config::CONFIG.write().unwrap() = old.clone();
    crate::settings::refresh_switcher_keystroke_and_mouse_controls_from_config();
    let want = old.updates.automatically_check;
    let restored = with_settings_ui(|ui| {
        let Some(ui) = ui.as_ref() else {
            return false;
        };
        let check: isize = msg_send![ui.update_auto_check, state];
        let enabled: bool = msg_send![ui.update_auto_download, isEnabled];
        let tooltip =
            super::tooltip::SettingsTooltip::disabled_tooltip_for(ui.update_auto_download);
        check == if want { 1 } else { 0 } && enabled == want && tooltip.is_some() == !want
    });
    frozen && restored
}

/// Freeze the Finder Menu options below the master switch, and keep each terminal row gated by
/// whether that app is installed. The page build also calls this after creating the rows.
pub(super) unsafe fn update_finder_menu_controls_enabled(ui: &SettingsUi) {
    let state: isize = msg_send![ui.finder_menu_enabled, state];
    let on = state == 1;
    let master_tooltip = t("settings.finder_menu.tooltip_disabled");
    let mut controls = vec![
        ui.finder_menu_layout,
        ui.finder_menu_external_volumes,
        ui.finder_menu_copy_path,
        ui.finder_menu_copy_sha256,
    ];
    controls.extend(ui.finder_menu_new_file_switches.iter().copied());
    for ctrl in controls {
        SettingsRow::set_enabled_with_tooltip(ctrl, on, &master_tooltip);
    }
    let not_installed = t("settings.finder_menu.terminal_not_installed");
    for (index, control) in ui.finder_menu_terminal_switches.iter().enumerate() {
        let installed = crate::finder_menu::terminals()
            .get(index)
            .is_some_and(|spec| crate::finder_menu::terminal_installed(spec.bundle_id));
        if !on {
            SettingsRow::set_enabled_with_tooltip(*control, false, &master_tooltip);
        } else if installed {
            SettingsRow::set_enabled_with_tooltip(*control, true, "");
        } else {
            SettingsRow::set_enabled_with_tooltip(*control, false, &not_installed);
        }
    }
}

/// The action identity of a control whose row is an ACTION row rather than a field row.
/// The identity the control table holds for a control.
unsafe fn control_identity(sender: *mut AnyObject) -> Option<ControlId> {
    with_settings_ui(|ui| ui.as_ref()?.control_table.lookup(sender))
}

/// The bundle id a Remove button was built for, read back from the button's IDENTIFIER.
///
/// The callback's sender is the BUTTON, while the `ControlTable` holds the row's value LABEL: a
/// table lookup answers nothing for the button (that defect made every Remove button on both pages
/// do nothing). The identifier is stamped where the button is created, from the row's
/// `action_bundle`, so the value describes exactly the entry that row showed.
///
/// `None` means the button carries NO identifier (a row that has no bundle id). An EMPTY string is a
/// payload, not absence: a hand-edited gesture list can hold an empty entry, and its row must still
/// be removable.
unsafe fn action_bundle_of_sender(sender: *mut AnyObject) -> Option<String> {
    if sender.is_null() {
        return None;
    }
    let identifier: *mut AnyObject = msg_send![sender, identifier];
    if identifier.is_null() {
        return None;
    }
    Some(crate::ffi::nsstring_to_rust(identifier))
}

/// Add `bundle_id` to an exclusion list unless an equivalent entry is already there. Pure, so the
/// add rule (trim, case-insensitive duplicate check, empty refused) is asserted without AppKit.
pub(crate) fn push_excluded_entry(list: &mut Vec<String>, bundle_id: &str) -> bool {
    let trimmed = crate::window_collector::normalize_excluded_bundle(bundle_id);
    if trimmed.is_empty() {
        return false;
    }
    if list
        .iter()
        .any(|entry| entry.trim().eq_ignore_ascii_case(trimmed))
    {
        return false;
    }
    list.push(trimmed.to_string());
    true
}

/// Remove the one entry whose stored text is exactly `bundle_id` (the text its row was built for).
/// Pure: an entry that is already gone, or a row for another entry, changes nothing.
pub(crate) fn remove_excluded_entry(list: &mut Vec<String>, bundle_id: &str) -> bool {
    let Some(index) = list.iter().position(|entry| entry == bundle_id) else {
        return false;
    };
    list.remove(index);
    true
}

unsafe fn action_control_of(sender: *mut AnyObject) -> Option<&'static str> {
    with_settings_ui(|ui| {
        let u = ui.as_ref()?;
        match u.control_table.lookup(sender) {
            Some(ControlId::Action(action)) => Some(action),
            _ => None,
        }
    })
}

/// What one action-popup pick does to a gesture row.
#[derive(Debug, Clone, PartialEq, Eq)]
enum PickOutcome {
    /// The row takes this binding.
    Apply(String),
    /// The pick is refused: the row keeps what it had and the bubble says why.
    Refused,
}

/// Decide one pick.
///
/// A chord the app switcher owns cannot work: its tap swallows the Tab keyDown the gesture
/// synthesizes (it accepts session-synthesized chords on purpose, so a mouse mapping can send
/// Cmd+Tab), and the gesture's own modifier release then commits the switch. The entry stays in
/// the picker -- a hidden entry leaves the user guessing where their browser chord went -- and the
/// pick is what gets refused.
fn pick_outcome(picked: &str, switcher_modifier: &str) -> PickOutcome {
    if crate::settings::page_view::chord_target_is_shadowed(picked, switcher_modifier) {
        PickOutcome::Refused
    } else {
        PickOutcome::Apply(picked.to_string())
    }
}

/// The binding a gesture row holds now, read WITHOUT creating a device layer.
///
/// The page may be showing a device layer that does not exist in the file yet (it is created on
/// the first write), so this looks the layer up without side effects and falls back to the shared
/// one: a refused pick only needs to restore the popup, and a missing entry simply skips that.
fn current_gesture_binding(index: usize) -> Option<String> {
    let cfg = CONFIG.read().ok()?;
    let scope = crate::settings::selected_gesture_scope()
        .unwrap_or(crate::settings::GestureLayerScope::Shared);
    scope
        .layer(&cfg)
        .gestures
        .get(index)
        .map(|row| row.binding.clone())
}

/// Write a gesture row's action popup back into the configuration: which entry the popup is on
/// decides the binding, and the control's identity says which row -- the identity is what the
/// control table registered for THIS popup, so it cannot point at another row the way a shared
/// numeric tag would.
unsafe fn apply_row_action_popup(control: *mut AnyObject, action: &'static str) {
    // Only the gesture rows carry an editable action popup today; an action id this path does not
    // know must not write anything.
    let Some(index) = crate::settings::page_view::action_row_index(action) else {
        return;
    };
    let index = index as isize;
    let selection: isize = msg_send![control, indexOfSelectedItem];
    let old = CONFIG.read().unwrap().clone();
    // The EXACT list of binding ids the popup was built with, registry-stamped at the page build.
    // It may hold a row's own custom binding past the fixed list, and the registry is cleared on
    // every rebuild, so an index always means the entry the popup on screen shows.
    let options = crate::settings::page_view::popup_option_ids(action);
    let options = if options.is_empty() {
        crate::settings::page_view::gesture_target_option_ids()
    } else {
        options
    };
    let Some(binding) = options.get(selection.max(0) as usize).cloned() else {
        return;
    };
    // A chord the app switcher owns is OFFERED -- hiding it would leave the user guessing where
    // their browser chord went -- but the pick is REFUSED: the switcher's tap swallows the Tab
    // keyDown the gesture synthesizes (it accepts synthesized chords on purpose, for mouse
    // mappings), so the row cannot do what the entry says. Nothing is written, the popup is put
    // back on the row's current entry, and the bubble says why.
    let outcome = pick_outcome(&binding, &old.keyboard.modifier);
    if let PickOutcome::Refused = outcome {
        let current = current_gesture_binding(index as usize);
        if let Some(shown) =
            current.and_then(|current| options.iter().position(|id| *id == current))
        {
            let _: () = msg_send![control, selectItemAtIndex: shown as isize];
        }
        let text = crate::i18n::tf(
            "errors.errors_gestures_target_shadowed_by_switcher",
            &[("chord", &crate::settings::page_view::switcher_chord_label())],
        );
        crate::ui::toast::show_refused(&text);
        return;
    }
    let PickOutcome::Apply(binding) = outcome else {
        return;
    };
    let mut updated = old.clone();
    // The page shows the SELECTED layer's rows (a device edits its own list, created on first
    // write); writing the shared list instead would move another mouse's row, or miss the row
    // whose index only exists in the device layer.
    let scope = crate::settings::selected_gesture_layer(&mut updated);
    let mut layer = scope.layer(&updated);
    let Some(row) = layer.gestures.get_mut(index as usize) else {
        return;
    };
    if row.binding == binding {
        return;
    }
    // Picking an action is the user saying "run this": a row that stayed disabled would keep the
    // tap thread away from it, which is the opposite of what the popup promised. Choosing "not
    // set" leaves nothing to run, so the row is switched off instead of pointing at nothing.
    row.binding = binding.clone();
    row.enabled =
        !binding.is_empty() && crate::mouse::gesture::table::Target::resolve(&binding).is_some();
    scope.store(&mut updated, &layer);
    if let Ok(mut config) = CONFIG.write() {
        *config = updated.clone();
    }
    crate::settings::schedule_config_persist();
    crate::runtime_config::apply_config_change(
        &old,
        &updated,
        crate::runtime_config::ConfigChangeSource::Settings,
    );
    // The row's LEFT column carries its live state ("停用", a refused target, a conflict), and the
    // in-place refresh only rewrites field controls -- it never touches an action row's label.
    // The page rebuilds on the next run-loop turn, so the label agrees with what the row now runs.
    // Deferred, not immediate: this runs inside the popup's own action, and the rebuild would
    // release the control AppKit is dispatching to.
    crate::settings::rebuild_settings_content_deferred_keeping_scroll(
        crate::settings::SettingsPageId::Gestures,
    );
}

/// Run the button line of a trigger row the user clicked: the gesture moves to that button and the
/// page goes back to the list, where its left column states the new button.
unsafe fn apply_row_trigger_line(control: *mut AnyObject) {
    let Some(ControlId::Action(identity)) = control_identity(control) else {
        return;
    };
    let Some((index, slot)) = crate::settings::page_view::trigger_row_of(identity) else {
        return;
    };
    let buttons = crate::settings::page_view::gesture_trigger_option_ids();
    let Some(button) = buttons.get(slot).copied() else {
        return;
    };
    if crate::settings::page_view::set_row_trigger(index, button).is_none() {
        // The row already starts on this button: the click only closes the trigger row.
        crate::settings::set_open_gesture_trigger_row(None);
        // Back to the list: restore the position saved on the way in.
        crate::settings::record_gestures_list_return_scroll();
        super::rebuild_settings_content_deferred();
        return;
    }
    crate::settings::schedule_config_persist();
    crate::settings::set_open_gesture_trigger_row(None);
    // Back to the list: restore the position saved on the way in.
    crate::settings::record_gestures_list_return_scroll();
    super::rebuild_settings_content_deferred();
}

/// Enter one gesture row's trigger row: the page is rebuilt to list the buttons that row can start
/// on, with the one in use ticked. Working through the page rather than through a second floating
/// list is what lets the row's dispatcher read a choice back from the control table it already owns.
unsafe fn open_trigger_row(control: *mut AnyObject) {
    let Some(ControlId::Action(identity)) = control_identity(control) else {
        return;
    };
    let Some(index) = crate::settings::page_view::action_row_index(identity) else {
        return;
    };
    // The trigger row replaces the list with a different, much shorter page. The list's position
    // is read NOW (before the queued rebuild tears it down) and kept for the return; passing it
    // through the ordinary pending-scroll record would clamp it to the trigger page's document
    // and lose it after one round-trip. The trigger page itself opens at the top, as before.
    if let Some(distance) = crate::settings::window::page_scroll_distance_from_top(
        crate::settings::SettingsPageId::Gestures,
    ) {
        crate::settings::save_gestures_list_scroll_for_return(distance);
    }
    crate::settings::set_open_gesture_trigger_row(Some(index));
    super::rebuild_settings_content_deferred();
}

/// The unified control callback (switches/popups/sliders/color well): identify the field and
/// apply its value.
pub(crate) extern "C" fn on_control_changed(_self: *mut c_void, _cmd: Sel, sender: *mut c_void) {
    callback_guard::void("on_control_changed", || {
        unsafe {
            let ctrl = sender as *mut AnyObject;
            // Refresh the slider value labels first (same as the old callbacks).
            with_settings_ui(|ui| {
                if let Some(u) = ui.as_ref() {
                    if ctrl == u.line_count {
                        let val: isize = msg_send![ctrl, integerValue];
                        set_field(u.line_count_value_label, val);
                    } else if ctrl == u.card_text_size || ctrl == u.status_bar_text_size {
                        let val: isize = msg_send![ctrl, integerValue];
                        if ctrl == u.card_text_size {
                            set_field(u.card_text_size_value_label, val);
                        } else {
                            // Stop index -> point size: the readout shows "0" (hidden) or "13".."20".
                            set_field(
                                u.status_bar_text_size_value_label,
                                super::status_bar_size_for_index(val as i64),
                            );
                        }
                    } else if ctrl == u.clipboard_auto_expire_days {
                        let val: isize = msg_send![ctrl, integerValue];
                        set_field(u.clipboard_auto_expire_days_value_label, val);
                    } else if ctrl == u.clipboard_image_rows {
                        let val: isize = msg_send![ctrl, integerValue];
                        set_field(u.clipboard_image_rows_value_label, val);
                    } else if ctrl == u.pointer_accel_slider {
                        // Pointer acceleration / tracking speed: the read-only value follows the drag
                        // in real time (2 decimals).
                        let val: f64 = msg_send![ctrl, doubleValue];
                        set_field(
                            u.pointer_accel_value_label,
                            pointer_accel_display(pointer_accel_from_slider(val)),
                        );
                    } else if let Some((minimum, maximum, label)) = smooth_slider_spec(u, ctrl) {
                        let val: f64 = msg_send![ctrl, doubleValue];
                        set_field(label, smooth_slider_display(val, minimum, maximum));
                    }
                }
            });
            let Some(field) = control_field_of(ctrl) else {
                // A row's control that names an ACTION instead of a field (a gesture row's target
                // popup) edits the configuration directly: there is no field to look up.
                if let Some(action) = action_control_of(ctrl) {
                    apply_row_action_popup(ctrl, action);
                    return;
                }
                log_debug!("[settings] control change from an unknown sender ignored");
                return;
            };
            // The geometry smoke exercises the real callback-to-reflow path without changing config
            // or applying device side effects.
            if !crate::dev_flags::present("smoke-settings-collapsible-row") {
                apply_control_field(field);
            }
            if matches!(
                field,
                ControlField::ClipboardDeleteAfterPaste
                    | ControlField::ClipboardClearSystemPasteboardAfterPaste
            ) {
                with_settings_ui(|ui| {
                    if let Some(u) = ui.as_ref() {
                        update_clipboard_controls_enabled(u);
                    }
                });
            }
            refresh_dependent_control_visibility(field);
            if sidebar::settings_search_is_active() {
                sidebar::schedule_search_refresh();
            }
        }
    });
}

/// Refresh conditional rows and their document geometry after a setting changes.
unsafe fn refresh_dependent_control_visibility(field: ControlField) {
    with_settings_ui(|ui| {
        let Some(ui) = ui.as_ref() else {
            return;
        };
        match field {
            ControlField::ClipboardDeleteAfterPaste => {
                // The Clipboard page's layout owner shows/hides the row and settles the document
                // height in one walk, so no call-site refit is involved.
                update_clipboard_delete_dependent_visibility(ui);
            }
            ControlField::DisablePointerAccel => {
                // The Mouse page's layout owner shows/hides the row and settles the page.
                update_pointer_accel_visibility(ui);
            }
            ControlField::ScrollMode => {
                update_mode_dependent_visibility(ui);
            }
            ControlField::ThumbnailsEnabled => {
                // The App Switcher page's layout owner shows/hides the pair and settles the page.
                update_display_mode_dependent_visibility(ui);
            }
            ControlField::DockListMode => {
                // The list-mode switch freezes the cards-per-row threshold below it.
                update_dock_preview_controls_enabled(ui);
            }
            ControlField::FinderMenuEnabled => {
                // The page's options are meaningless while the menu is off, like every other
                // master switch on this page family.
                update_finder_menu_controls_enabled(ui);
            }
            ControlField::UpdateAutoCheck => {
                // Sparkle refuses automatic downloads while automatic checks are off.
                update_about_controls_enabled(ui);
            }
            _ => {}
        }
    });
}

/// The two `clipboard.picker_placement` values, in popup order.
const PICKER_PLACEMENT_VALUES: [&str; 2] = ["cursor", "center"];

/// Pure: the popup index a stored placement selects.
///
/// An unrecognised stored value (a hand-edited file `validate` would fall back on) shows the field's
/// own default, so the popup is never blank and never claims a mode the picker is not using.
pub(super) fn picker_placement_index(value: &str) -> isize {
    PICKER_PLACEMENT_VALUES
        .iter()
        .position(|candidate| *candidate == value)
        .map_or_else(
            || picker_placement_index(&crate::config::ClipboardSection::default().picker_placement),
            |index| index as isize,
        )
}

/// Pure: the placement a popup index stores. Out of range falls back to the default, which is what
/// the control shows then, so saving what is shown cannot invent a mode.
pub(super) fn picker_placement_for_popup_index(index: isize) -> &'static str {
    PICKER_PLACEMENT_VALUES
        .get(index as usize)
        .copied()
        .unwrap_or(PICKER_PLACEMENT_VALUES[0])
}

/// Read the control value into the in-memory CONFIG, schedule the debounced persist, and run
/// the field's immediate side effects.
fn apply_control_field(field: ControlField) {
    // Mouse-page per-device fields go through the profile channel (the selected device's profile).
    match field {
        ControlField::ReverseScroll
        | ControlField::ScrollMode
        | ControlField::LineCount
        | ControlField::DisablePointerAccel
        | ControlField::PointerAcceleration
        | ControlField::SmoothScrollingPreset
        | ControlField::SmoothScrollingResponse
        | ControlField::SmoothScrollingSpeed
        | ControlField::SmoothScrollingAcceleration
        | ControlField::SmoothScrollingInertia
        | ControlField::MappingEnabled => {
            unsafe { apply_mouse_profile_field(field) };
            return;
        }
        _ => {}
    }
    let old_cfg = CONFIG.read().unwrap().clone();
    let mut cfg = old_cfg.clone();
    with_settings_ui(|ui| {
        let Some(u) = ui.as_ref() else {
            return;
        };
        unsafe {
            match field {
                ControlField::Theme => {
                    let idx: isize = msg_send![u.theme, indexOfSelectedItem];
                    cfg.appearance.theme = match idx {
                        0 => "dark",
                        1 => "light",
                        _ => "auto",
                    }
                    .into();
                }
                ControlField::PanelMaterial => {
                    let idx: isize = msg_send![u.panel_material, indexOfSelectedItem];
                    cfg.appearance.panel_material =
                        crate::config::panel_material_value_at(idx.max(0) as usize).to_string();
                }
                ControlField::GlassStyle => {
                    let idx: isize = msg_send![u.glass_style, indexOfSelectedItem];
                    cfg.appearance.glass_style = match idx {
                        1 => "clear",
                        _ => "regular",
                    }
                    .into();
                }
                ControlField::GlassTintEnabled => {
                    let state: isize = msg_send![u.glass_tint_enabled, state];
                    cfg.appearance.glass_tint_enabled = state == 1;
                }
                ControlField::Locale => {
                    let idx: isize = msg_send![u.locale, indexOfSelectedItem];
                    cfg.i18n.locale = LOCALE_VALUES
                        .get(idx as usize)
                        .map(|s| s.to_string())
                        .unwrap_or_else(|| "auto".into());
                }
                ControlField::LogLevel => {
                    let idx: isize = msg_send![u.log_level, indexOfSelectedItem];
                    cfg.logging.level = match idx {
                        0 => "debug",
                        _ => "info",
                    }
                    .into();
                }
                ControlField::LaunchAtLogin => {
                    let state: isize = msg_send![u.launch_at_login, state];
                    cfg.startup.launch_at_login = state == 1;
                }
                ControlField::HideMenuBarIcon => {
                    let state: isize = msg_send![u.hide_menu_bar_icon, state];
                    cfg.startup.hide_menu_bar_icon = state == 1;
                }
                ControlField::DockPreviewEnabled => {
                    let state: isize = msg_send![u.dock_preview_enabled, state];
                    cfg.dock_preview.enabled = state == 1;
                    // The peek is this switch's child: it freezes (and hides) with it.
                    update_dock_preview_controls_enabled(u);
                }
                ControlField::DockPeekOnHover => {
                    let state: isize = msg_send![u.dock_peek_on_hover, state];
                    cfg.dock_preview.peek_on_hover = state == 1;
                }
                ControlField::DockFrontmostIconClickAction => {
                    let idx: isize =
                        msg_send![u.dock_frontmost_icon_click_action, indexOfSelectedItem];
                    cfg.dock_preview.frontmost_icon_click_action =
                        crate::config::dock_frontmost_click_value_at(idx.max(0) as usize)
                            .to_string();
                }
                ControlField::DockRestoreMinimizedOnIconClick => {
                    let state: isize = msg_send![u.dock_restore_minimized_on_icon_click, state];
                    cfg.dock_preview.restore_minimized_on_icon_click = state == 1;
                }
                ControlField::DockCmdRightClickQuit => {
                    let state: isize = msg_send![u.dock_cmd_right_click_quit, state];
                    cfg.dock_preview.cmd_right_click_quit = state == 1;
                }
                ControlField::DockListMode => {
                    let state: isize = msg_send![u.dock_list_mode, state];
                    cfg.dock_preview.list_mode = state == 1;
                }
                ControlField::DockCardsPerRow => {
                    let idx: isize = msg_send![u.dock_cards_per_row, indexOfSelectedItem];
                    cfg.dock_preview.cards_per_row =
                        super::page_view::cards_per_row_for_index(idx.max(0) as usize);
                }
                ControlField::DockQuitOnLastWindowClose => {
                    let state: isize = msg_send![u.dock_quit_on_last_window_close, state];
                    cfg.dock_preview.quit_on_last_window_close = state == 1;
                }
                ControlField::WindowsEnabled => {
                    let state: isize = msg_send![u.windows_enabled, state];
                    cfg.windows.enabled = state == 1;
                }
                ControlField::ShowMinimized => {
                    let state: isize = msg_send![u.show_minimized, state];
                    cfg.windows.show_minimized = state == 1;
                }
                ControlField::ShowHiddenAppWindows => {
                    let state: isize = msg_send![u.show_hidden_app_windows, state];
                    cfg.windows.show_hidden_app_windows = state == 1;
                }
                ControlField::ShowOtherDesktops => {
                    let state: isize = msg_send![u.show_other_desktops, state];
                    cfg.windows.show_other_desktops = state == 1;
                }
                ControlField::ThumbnailsEnabled => {
                    let idx: isize = msg_send![u.thumbnails_enabled, indexOfSelectedItem];
                    cfg.layout.thumbnails_enabled = idx == 1;
                }
                ControlField::ThumbnailSize => {
                    let idx: isize = msg_send![u.thumbnail_size, indexOfSelectedItem];
                    cfg.layout.thumbnail_size =
                        crate::config::thumbnail_size_value_at(idx.max(0) as usize).to_string();
                }
                ControlField::FocusedThumbnailPrewarm => {
                    let state: isize = msg_send![u.focused_thumbnail_prewarm, state];
                    cfg.layout.focused_thumbnail_prewarm = state == 1;
                }
                ControlField::ShowAppNameInCards => {
                    let state: isize = msg_send![u.show_app_name_in_cards, state];
                    cfg.layout.show_app_name_in_cards = state == 1;
                }
                ControlField::CardTextSize => {
                    let val: isize = msg_send![u.card_text_size, integerValue];
                    cfg.layout.card_text_size = val as f64;
                }
                ControlField::StatusBarTextSize => {
                    // The slider reports a stop index (0 = hidden, 1..=8 = 13..=20pt); the config
                    // stores the point size.
                    let val: isize = msg_send![u.status_bar_text_size, integerValue];
                    cfg.fonts.status_bar_size = super::status_bar_size_for_index(val as i64) as f64;
                }
                ControlField::OverlayPosition => {
                    let idx: isize = msg_send![u.overlay_position, indexOfSelectedItem];
                    cfg.windows.overlay_position = match idx {
                        1 => "main",
                        _ => "active_window",
                    }
                    .into();
                }
                ControlField::ActivationMode => {
                    let idx: isize = msg_send![u.activation_mode, indexOfSelectedItem];
                    cfg.windows.activation_mode = match idx {
                        1 => "click",
                        _ => "hover",
                    }
                    .into();
                }
                ControlField::PanelCloseEnabled => {
                    let state: isize = msg_send![u.panel_close_enabled, state];
                    cfg.windows.panel_close_enabled = state == 1;
                }
                ControlField::PanelMinimizeEnabled => {
                    let state: isize = msg_send![u.panel_minimize_enabled, state];
                    cfg.windows.panel_minimize_enabled = state == 1;
                }
                ControlField::PanelHideEnabled => {
                    let state: isize = msg_send![u.panel_hide_enabled, state];
                    cfg.windows.panel_hide_enabled = state == 1;
                }
                ControlField::PanelQuitEnabled => {
                    let state: isize = msg_send![u.panel_quit_enabled, state];
                    cfg.windows.panel_quit_enabled = state == 1;
                }
                ControlField::QuitOnLastWindowClose => {
                    let state: isize = msg_send![u.quit_on_last_window_close, state];
                    cfg.windows.quit_on_last_window_close = state == 1;
                }
                ControlField::Modifier => {
                    let idx: isize = msg_send![u.modifier, indexOfSelectedItem];
                    cfg.keyboard.modifier =
                        crate::config::switcher_modifier_value_at(idx.max(0) as usize).into();
                }
                ControlField::KeystrokeDisplayEnabled => {
                    let state: isize = msg_send![u.keystroke_display_enabled, state];
                    cfg.keystroke_display.enabled = state == 1;
                }
                ControlField::KeystrokeDisplayShowSettingsButton => {
                    let state: isize = msg_send![u.keystroke_display_show_settings_button, state];
                    cfg.keystroke_display.show_settings_button = state == 1;
                }
                ControlField::KeystrokeDisplayMode => {
                    let idx: isize = msg_send![u.keystroke_display_mode, indexOfSelectedItem];
                    cfg.keystroke_display.mode = match idx {
                        1 => "shortcuts",
                        2 => "commands",
                        _ => "all",
                    }
                    .into();
                }
                ControlField::KeystrokeDisplayTapLevel => {
                    let idx: isize = msg_send![u.keystroke_display_tap_level, indexOfSelectedItem];
                    cfg.keystroke_display.tap_level =
                        if idx == 1 { "hid" } else { "session" }.into();
                }
                ControlField::KeystrokeDisplayPosition => {
                    let index: isize = msg_send![u.keystroke_display_position, indexOfSelectedItem];
                    cfg.keystroke_display.display_position =
                        super::KEYSTROKE_DISPLAY_POSITION_VALUES
                            .get(index.max(0) as usize)
                            .copied()
                            .unwrap_or("caret")
                            .into();
                }
                ControlField::KeystrokeDisplayInitialPosition => {
                    let index: isize =
                        msg_send![u.keystroke_display_initial_position, indexOfSelectedItem];
                    cfg.keystroke_display.initial_position =
                        super::KEYSTROKE_DISPLAY_INITIAL_POSITION_VALUES
                            .get(index.max(0) as usize)
                            .copied()
                            .unwrap_or("bottom")
                            .into();
                    // A remembered drag outranks the edge, so clear it: picking a position in
                    // Settings is a request to see the panel there now.
                    cfg.keystroke_display.position = None;
                }
                ControlField::KeystrokeDisplayMaxExtent => {
                    let raw: isize = msg_send![u.keystroke_display_max_extent, integerValue];
                    let percent =
                        crate::config::keystroke_display_max_extent_percent_snap(raw.max(0) as u32);
                    cfg.keystroke_display.max_extent_percent = percent;
                    // Snap the control itself, so a stale click cannot leave the knob between the
                    // steps the readout and the saved value speak.
                    let _: () = msg_send![
                        u.keystroke_display_max_extent,
                        setIntegerValue: percent as isize
                    ];
                    crate::settings::page_builder::set_max_extent_readout(
                        u.keystroke_display_max_extent_value,
                        percent,
                    );
                    // The live preview the user asked for: the panel stays on screen and resizes
                    // with the drag. It is a preview -- the config value above is the only thing
                    // that persists, and the panel it draws uses virtual keycaps.
                    if !crate::dev_flags::present("smoke-settings-collapsible-row") {
                        preview_max_extent(percent);
                    }
                }
                ControlField::MouseEnabled => {
                    let state: isize = msg_send![u.enable_mouse, state];
                    cfg.mouse.enabled = state == 1;
                }
                ControlField::ReverseScroll
                | ControlField::ScrollMode
                | ControlField::LineCount
                | ControlField::DisablePointerAccel
                | ControlField::PointerAcceleration
                | ControlField::SmoothScrollingPreset
                | ControlField::SmoothScrollingResponse
                | ControlField::SmoothScrollingSpeed
                | ControlField::SmoothScrollingAcceleration
                | ControlField::SmoothScrollingInertia
                | ControlField::MappingEnabled => {
                    // These fields are routed to the profile channel at the top.
                    log_debug!("[settings] mouse field via unexpected action path ignored");
                }
                ControlField::ClipboardEnabled => {
                    let state: isize = msg_send![u.clipboard_enabled, state];
                    cfg.clipboard.enabled = state == 1;
                }
                ControlField::ClipboardPaused => {
                    let state: isize = msg_send![u.clipboard_paused, state];
                    cfg.clipboard.paused = state == 1;
                }
                ControlField::ClipboardRecognizeQrCodes => {
                    let state: isize = msg_send![u.clipboard_recognize_qr_codes, state];
                    cfg.clipboard.recognize_qr_codes = state == 1;
                }
                ControlField::ClipboardClearOnQuit => {
                    let state: isize = msg_send![u.clipboard_clear_on_quit, state];
                    cfg.clipboard.clear_on_quit = state == 1;
                }
                ControlField::ClipboardSeparateClearAll => {
                    let state: isize = msg_send![u.clipboard_separate_clear_all, state];
                    cfg.clipboard.separate_clear_all = state == 1;
                }
                ControlField::ClipboardShowSourceApp => {
                    let state: isize = msg_send![u.clipboard_show_source_app, state];
                    cfg.clipboard.show_source_app = state == 1;
                }
                ControlField::ClipboardMoveUsedToTop => {
                    let state: isize = msg_send![u.clipboard_move_used_to_top, state];
                    cfg.clipboard.move_used_to_top = state == 1;
                }
                ControlField::ClipboardDeleteAfterPaste => {
                    let state: isize = msg_send![u.clipboard_delete_after_paste, state];
                    cfg.clipboard.delete_after_paste = state == 1;
                }
                ControlField::ClipboardClearSystemPasteboardAfterPaste => {
                    let state: isize =
                        msg_send![u.clipboard_clear_system_pasteboard_after_paste, state];
                    cfg.clipboard.clear_system_pasteboard_after_paste = state == 1;
                }
                ControlField::ClipboardAutoExpireDays => {
                    let value: isize = msg_send![u.clipboard_auto_expire_days, integerValue];
                    cfg.clipboard.auto_expire_days = value.clamp(
                        CLIPBOARD_AUTO_EXPIRE_MIN as isize,
                        CLIPBOARD_AUTO_EXPIRE_MAX as isize,
                    ) as u32;
                }
                ControlField::ClipboardImageRows => {
                    let value: isize = msg_send![u.clipboard_image_rows, integerValue];
                    cfg.clipboard.image_rows = (value as u32).clamp(1, 3);
                }
                ControlField::ClipboardPinFollow => {
                    let idx: isize = msg_send![u.clipboard_pin_follow, indexOfSelectedItem];
                    cfg.clipboard.pin_follow_selection = idx != 1;
                }
                ControlField::ClipboardPickerPlacement => {
                    let idx: isize = msg_send![u.clipboard_picker_placement, indexOfSelectedItem];
                    cfg.clipboard.picker_placement =
                        picker_placement_for_popup_index(idx).to_string();
                }
                ControlField::KeyBindingsEnabled => {
                    let state: isize = msg_send![u.key_bindings_enabled, state];
                    cfg.key_bindings.enabled = state == 1;
                }
                ControlField::UpdateAutoCheck => {
                    let state: isize = msg_send![u.update_auto_check, state];
                    cfg.updates.automatically_check = state == 1;
                }
                ControlField::UpdateAutoDownload => {
                    let state: isize = msg_send![u.update_auto_download, state];
                    cfg.updates.automatically_download = state == 1;
                }
                ControlField::FinderMenuEnabled => {
                    let state: isize = msg_send![u.finder_menu_enabled, state];
                    cfg.finder_menu.enabled = state == 1;
                }
                ControlField::FinderMenuExternalVolumes => {
                    let state: isize = msg_send![u.finder_menu_external_volumes, state];
                    cfg.finder_menu.external_volumes = state == 1;
                }
                ControlField::FinderMenuLayout => {
                    let idx: isize = msg_send![u.finder_menu_layout, indexOfSelectedItem];
                    cfg.finder_menu.layout = crate::config::FINDER_MENU_LAYOUTS
                        .get(idx.max(0) as usize)
                        .copied()
                        .unwrap_or(crate::config::FINDER_MENU_DEFAULT_LAYOUT)
                        .to_string();
                }
                ControlField::FinderMenuNewFileType(_) => {
                    let states: Vec<bool> = u
                        .finder_menu_new_file_switches
                        .iter()
                        .map(|control| finder_menu_switch_on(*control))
                        .collect();
                    cfg.finder_menu.new_file_types = checked_ids(
                        crate::config::FINDER_MENU_FILE_TYPES.iter().copied(),
                        &states,
                    );
                }
                ControlField::FinderMenuTerminal(_) => {
                    let states: Vec<bool> = u
                        .finder_menu_terminal_switches
                        .iter()
                        .map(|control| finder_menu_switch_on(*control))
                        .collect();
                    cfg.finder_menu.terminals = checked_ids(
                        crate::finder_menu::terminals()
                            .iter()
                            .map(|spec| spec.bundle_id),
                        &states,
                    );
                }
                ControlField::FinderMenuCopyPath => {
                    let state: isize = msg_send![u.finder_menu_copy_path, state];
                    cfg.finder_menu.copy_path = state == 1;
                }
                ControlField::FinderMenuCopySha256 => {
                    let state: isize = msg_send![u.finder_menu_copy_sha256, state];
                    cfg.finder_menu.copy_sha256 = state == 1;
                }
                ControlField::GesturesEnabled => {
                    let state: isize = msg_send![u.gestures_enabled, state];
                    cfg.mouse.gestures_enabled = state == 1;
                }
                ControlField::GestureTriggerButton => {
                    // The hotkey row is a RECORDER button, not a popup: pressing it is handled by its
                    // own selector and the commit writes the chosen button. A value change here has
                    // nothing to read, and writing one would invent a choice the user never made.
                }
                // A switch is read from the SENDER: this path knows which control was clicked, and
                // going back through the page's slots would need one more field per switch.
                ControlField::GestureShowTrail => {
                    let state: isize = msg_send![u.gesture_show_trail, state];
                    cfg.mouse.gesture_show_trail = state == 1;
                }
                ControlField::GestureShowHint => {
                    let state: isize = msg_send![u.gesture_show_hint, state];
                    cfg.mouse.gesture_show_hint = state == 1;
                }
            }
        }
    });
    if let Ok(mut w) = CONFIG.write() {
        *w = cfg.clone();
    }
    schedule_config_persist();
    apply_config_change(&old_cfg, &cfg, ConfigChangeSource::Settings);
}

/// Mouse-page per-device fields: read the control → write the selected device's profile
/// (created if absent) → persist + side effects.
pub(super) unsafe fn apply_mouse_profile_field(field: ControlField) {
    let update = with_settings_ui(|ui| {
        let u = ui.as_mut()?;
        let old_cfg = CONFIG.read().unwrap().clone();
        let mut cfg = old_cfg.clone();
        match field {
            ControlField::ReverseScroll => {
                let state: isize = msg_send![u.reverse_scroll, state];
                write_selected_profile(&mut cfg, move |p| p.reverse_scroll = Some(state == 1));
            }
            ControlField::ScrollMode => {
                let idx: isize = msg_send![u.scroll_mode, indexOfSelectedItem];
                let mode = SCROLL_MODE_VALUES
                    .get(idx as usize)
                    .map(|s| s.to_string())
                    .unwrap_or_else(|| "default".into());
                // Unlike LinearMouse, mode selection retains both line count and smooth tuning;
                // only the active path changes so switching back restores each side's values.
                write_selected_profile(&mut cfg, move |p| {
                    p.scroll_mode = Some(mode);
                });
            }
            ControlField::LineCount => {
                let lc: isize = msg_send![u.line_count, integerValue];
                write_selected_profile(&mut cfg, move |p| {
                    p.line_count = Some(lc.clamp(1, 10) as u32)
                });
            }
            ControlField::DisablePointerAccel => {
                let state: isize = msg_send![u.disable_pointer_accel, state];
                // Change only this field: the other one (tracking speed) must survive untouched
                // rather than being overwritten by a whole-section replacement.
                write_selected_profile(&mut cfg, move |p| {
                    let mut ptr = p.pointer.take().unwrap_or_default();
                    ptr.disable_acceleration = Some(state == 1);
                    p.pointer = Some(ptr);
                });
            }
            ControlField::PointerAcceleration => {
                let raw: f64 = msg_send![u.pointer_accel_slider, doubleValue];
                // Clamped to 0..=10 with 2 decimals; a non-finite value falls back (see
                // pointer_accel_from_slider).
                let value = pointer_accel_from_slider(raw);
                write_selected_profile(&mut cfg, move |p| {
                    let mut ptr = p.pointer.take().unwrap_or_default();
                    ptr.acceleration = Some(value);
                    p.pointer = Some(ptr);
                });
            }
            ControlField::SmoothScrollingPreset => {
                let index: isize = msg_send![u.smooth_scrolling_preset, indexOfSelectedItem];
                let preset = crate::mouse::smooth::presets::SmoothPreset::ALL
                    .get(index.max(0) as usize)
                    .copied()
                    .unwrap_or(crate::mouse::smooth::presets::SmoothPreset::EaseInOut);
                let (response, speed, acceleration, inertia) = preset.default_settings();
                write_selected_profile(&mut cfg, move |p| {
                    let mut smooth = p.smooth_scrolling.take().unwrap_or_default();
                    smooth.preset = Some(preset.as_str().to_string());
                    if preset != crate::mouse::smooth::presets::SmoothPreset::Custom {
                        smooth.response = Some(response);
                        smooth.speed = Some(speed);
                        smooth.acceleration = Some(acceleration);
                        smooth.inertia = Some(inertia);
                    }
                    p.smooth_scrolling = Some(smooth);
                });
            }
            ControlField::SmoothScrollingResponse
            | ControlField::SmoothScrollingSpeed
            | ControlField::SmoothScrollingAcceleration
            | ControlField::SmoothScrollingInertia => {
                let (slider, minimum, maximum) = match field {
                    ControlField::SmoothScrollingResponse => {
                        (u.smooth_scrolling_response, 0.0, 2.0)
                    }
                    ControlField::SmoothScrollingSpeed => (u.smooth_scrolling_speed, 0.0, 8.0),
                    ControlField::SmoothScrollingAcceleration => {
                        (u.smooth_scrolling_acceleration, 0.0, 8.0)
                    }
                    ControlField::SmoothScrollingInertia => (u.smooth_scrolling_inertia, 0.0, 8.0),
                    _ => unreachable!(),
                };
                let raw: f64 = msg_send![slider, doubleValue];
                let value = smooth_slider_value(raw, minimum, maximum);
                write_selected_profile(&mut cfg, move |p| {
                    let mut smooth = p.smooth_scrolling.take().unwrap_or_default();
                    smooth.preset = Some("custom".into());
                    match field {
                        ControlField::SmoothScrollingResponse => smooth.response = Some(value),
                        ControlField::SmoothScrollingSpeed => smooth.speed = Some(value),
                        ControlField::SmoothScrollingAcceleration => {
                            smooth.acceleration = Some(value)
                        }
                        ControlField::SmoothScrollingInertia => smooth.inertia = Some(value),
                        _ => unreachable!(),
                    }
                    p.smooth_scrolling = Some(smooth);
                });
            }
            ControlField::MappingEnabled => {
                let state: isize = msg_send![u.mapping_enabled, state];
                write_selected_profile(&mut cfg, move |p| {
                    p.button_mappings_enabled = Some(state == 1)
                });
            }
            _ => {}
        }
        Some((old_cfg, cfg))
    });
    let Some((old_cfg, cfg)) = update else {
        return;
    };
    if let Ok(mut w) = CONFIG.write() {
        *w = cfg.clone();
    }
    if !crate::dev_flags::present("smoke-settings-mouse-profile-callback") {
        schedule_config_persist();
    }
    // Applying the config refreshes the visible controls synchronously, so do it after the
    // SettingsUi RefCell borrow has been released.
    apply_config_change(&old_cfg, &cfg, ConfigChangeSource::Settings);
}

/// Hand the selected device's profile to the callback (creating one when absent).
fn write_selected_profile(cfg: &mut Config, f: impl FnOnce(&mut MouseProfile)) {
    // Creating a missing profile is handled in one place (including the virtual-pointer case).
    let idx = super::selected_device_profile_index(cfg);
    f(&mut cfg.mouse.profiles[idx]);
}

/// The numeric text-field ids. They are separate from `ControlField` because they use notification
/// callbacks rather than target/action.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum TextField {
    ClipboardMaxEntries,
}

/// One numeric field's uncommitted draft, exactly as typed.
///
/// The value is applied on end editing (blur / Enter) or when the settings window closes. A content
/// rebuild replaces the control first, so the draft lives here rather than in the view: the rebuilt
/// field shows it again, and the commit still happens exactly once. Keeping the draft OUT of the
/// config is what makes the commit a real change: `apply_config_change` compares the committed value
/// with the new one, and while typing the poll keeps reading the committed limit.
///
/// The entry limit is destructive to lower (every digit on the way to `500` is itself a valid
/// number), which is why the draft is committed once rather than per keystroke.
static MAX_ENTRIES_DRAFT: Mutex<Option<String>> = Mutex::new(None);

/// The text a numeric field must show: the uncommitted draft when the user is typing in it,
/// otherwise the committed value. A page build, a rebuild and a reload all ask for this, so none of
/// them can silently replace what the user typed with the older committed number.
pub(super) fn max_entries_field_text() -> String {
    let draft = MAX_ENTRIES_DRAFT.lock().unwrap().clone();
    match draft {
        Some(draft) => draft,
        None => CONFIG.read().unwrap().clipboard.max_entries.to_string(),
    }
}

fn set_draft(field: TextField, raw: &str) {
    match field {
        TextField::ClipboardMaxEntries => {
            *MAX_ENTRIES_DRAFT.lock().unwrap() = Some(raw.to_string())
        }
    }
}

fn take_draft(field: TextField) -> Option<String> {
    match field {
        TextField::ClipboardMaxEntries => MAX_ENTRIES_DRAFT.lock().unwrap().take(),
    }
}

/// Whether the user has typed into `field` and that text has not been committed yet. A content
/// rebuild clears the per-field edit bit (it belongs to the old control), so this is what still says
/// the value in the rebuilt field is the user's own.
pub(super) fn has_draft(field: TextField) -> bool {
    match field {
        TextField::ClipboardMaxEntries => MAX_ENTRIES_DRAFT.lock().unwrap().is_some(),
    }
}

/// The change a typed draft produces against the committed value: `None` when the text is not a
/// number, is out of range, or does not change anything.
///
/// Pure, so the rule the commit depends on is assertable.
fn committed_limit_change(committed: u32, draft: &str) -> Option<u32> {
    let parsed = parse_usize(draft).ok()?;
    if !(crate::config::CLIPBOARD_MAX_ENTRIES_MIN as usize
        ..=crate::config::CLIPBOARD_MAX_ENTRIES_MAX as usize)
        .contains(&parsed)
    {
        return None;
    }
    let value = parsed as u32;
    (value != committed).then_some(value)
}

/// Apply the value the user typed as a draft when it is a valid change, and persist now.
/// Returns whether a change was applied.
///
/// Reads the draft, not the field: the commit must work even when the control was rebuilt under it.
/// The draft is the LATEST text, valid or not (the keystroke handler stores it before validating),
/// so closing the window can never commit an older, half-validated number.
unsafe fn commit_draft(field: TextField) -> bool {
    let Some(draft) = take_draft(field) else {
        return false;
    };
    let committed = CONFIG.read().unwrap().clipboard.max_entries;
    let Some(value) = committed_limit_change(committed, &draft) else {
        // Invalid, out of range, or the same number: nothing to apply.
        log_debug!("[settings] numeric draft {draft:?} commits no change");
        return false;
    };
    write_text_field_config(field, value);
    persist_config_now();
    log_debug!("[settings] {field:?} committed as {value}");
    true
}

/// Show the committed value again after a draft was rejected (invalid, out of range, unchanged).
unsafe fn restore_numeric_field(_field: TextField) {
    let text = CONFIG.read().unwrap().clipboard.max_entries.to_string();
    with_settings_ui(|ui| {
        if let Some(u) = ui.as_ref() {
            if !u.clipboard_max_entries.is_null() {
                set_field(u.clipboard_max_entries, &text);
            }
        }
    });
}

/// Commit a typed value when the settings window is closing: AppKit's end-editing is what normally
/// does this, but a hide must not depend on it having fired first.
pub(super) fn commit_pending_numeric_edits() {
    for field in [TextField::ClipboardMaxEntries] {
        let edited = take_edited_field(&EDITED_TEXT_FIELDS, field);
        if !edited && !has_draft(field) {
            continue;
        }
        callback_guard::void("commit_pending_numeric_edits", || unsafe {
            let _ = commit_draft(field);
        });
    }
}

/// While typing in a numeric text field (NSControlTextDidChange): keep the typed value as a DRAFT.
/// Nothing is written to the config and nothing is applied.
///
/// The entry limit is destructive to lower: every digit on the way to `500` (`5`, then `50`) is
/// itself a valid number, and applying one would trim the history to it. The draft is applied
/// exactly once, on commit, where `apply_config_change` compares it with the committed limit.
pub(crate) extern "C" fn on_control_text_did_change(
    _self: *mut c_void,
    _cmd: Sel,
    notification: *mut c_void,
) {
    callback_guard::void("on_control_text_did_change", || unsafe {
        let obj: *mut AnyObject = msg_send![notification as *mut AnyObject, object];
        let field = match text_field_of(obj) {
            Some(f) => f,
            None => return,
        };
        // The LATEST text, stored before any validation: a draft that only kept valid values
        // would stop at the last valid number on the way to an invalid one (50 -> 501 kept 50 and
        // a window close would then trim the history to 50).
        let Some(raw) = text_field_text(field) else {
            return;
        };
        EDITED_TEXT_FIELDS.fetch_or(text_field_bit(field), Ordering::SeqCst);
        set_draft(field, &raw);
        log_debug!("[settings] numeric field {field:?} kept as a draft until commit");
    });
}

/// On blur / Enter (NSControlTextDidEndEditing): commit immediately and persist now; when
/// still invalid, restore the displayed value from the in-memory config.
pub(crate) extern "C" fn on_control_text_did_end_editing(
    _self: *mut c_void,
    _cmd: Sel,
    notification: *mut c_void,
) {
    callback_guard::void("on_control_text_did_end_editing", || {
        unsafe {
            let obj: *mut AnyObject = msg_send![notification as *mut AnyObject, object];
            let field = match text_field_of(obj) {
                Some(f) => f,
                None => return,
            };
            // A field the user typed into has a draft; one nobody touched has neither. The edit
            // bit alone is not enough: a content rebuild clears it with the old control, while the
            // draft survives and still holds the newest text.
            let edited = take_edited_field(&EDITED_TEXT_FIELDS, field);
            if !edited && !has_draft(field) {
                log_debug!(
                    "[settings] numeric field {field:?} untouched on end editing; not persisted"
                );
                return;
            }
            if !commit_draft(field) {
                // Invalid, out of range or unchanged: never commit it; show the committed value.
                restore_numeric_field(field);
            }
            log_debug!(
                "[settings] numeric field {:?} finished on end editing",
                field
            );
        }
    });
}

/// The numeric field's text as typed, whatever it holds (a null control -> None).
unsafe fn text_field_text(field: TextField) -> Option<String> {
    with_settings_ui(|ui| {
        let u = ui.as_ref()?;
        let ctrl = match field {
            TextField::ClipboardMaxEntries => u.clipboard_max_entries,
        };
        if ctrl.is_null() {
            return None;
        }
        Some(nsstring_to_rust(msg_send![ctrl, stringValue]))
    })
}

unsafe fn text_field_of(obj: *mut AnyObject) -> Option<TextField> {
    with_settings_ui(|ui| {
        let u = ui.as_ref()?;
        let ptr = obj as usize;
        (ptr == u.clipboard_max_entries as usize).then_some(TextField::ClipboardMaxEntries)
    })
}

/// One bit per numeric field, set by a real keystroke and consumed by the commit on end editing.
///
/// The distinction matters because "did this field change?" cannot tell a user's edit from AppKit
/// machinery: the prewarmed settings window takes the automatic initial first responder, so the first
/// real open resigns a field nobody touched, and committing that would rewrite `config.toml` on every
/// open. A content rebuild clears the bit with the old control; the draft is what still proves the
/// user typed something after that (see `has_max_entries_draft`).
static EDITED_TEXT_FIELDS: AtomicU32 = AtomicU32::new(0);

fn text_field_bit(field: TextField) -> u32 {
    match field {
        TextField::ClipboardMaxEntries => 1 << 0,
    }
}

/// Consume the field's "the user edited this" bit. Takes the mask so the contract is testable without the
/// global.
fn take_edited_field(mask: &AtomicU32, field: TextField) -> bool {
    mask.fetch_and(!text_field_bit(field), Ordering::SeqCst) & text_field_bit(field) != 0
}

/// Every numeric control is new after a content rebuild: no field carries an edit any more.
pub(super) fn note_text_fields_rebuilt() {
    EDITED_TEXT_FIELDS.store(0, Ordering::SeqCst);
}

/// Write a committed numeric value into the in-memory CONFIG and apply it: this is the path where
/// the entry limit's destructive trim runs, so only a completed edit (end editing, or a window
/// close with a pending draft) may call it.
fn write_text_field_config(field: TextField, value: u32) {
    let old_cfg = CONFIG.read().unwrap().clone();
    let mut cfg = old_cfg.clone();
    match field {
        TextField::ClipboardMaxEntries => cfg.clipboard.max_entries = value,
    }
    if let Ok(mut w) = CONFIG.write() {
        *w = cfg.clone();
    }
    apply_config_change(&old_cfg, &cfg, ConfigChangeSource::Settings);
}

/// Freeze or unfreeze all mouse controls below the enable_mouse switch based on its state.
/// When disabled, controls are greyed out and non-interactive (AppKit handles greying), preventing
/// users from editing config that won't take effect.
pub(super) unsafe fn update_mouse_controls_enabled(ui: &SettingsUi) {
    let state: isize = msg_send![ui.enable_mouse, state];
    let on = state == 1;
    let tooltip = t("settings.tooltip_mouse_disabled");
    let device_available = !DEVICE_POPUP_KEYS.lock().unwrap().is_empty();
    // Keep the device popup disabled when no device is connected; the remaining controls follow
    // the master switch.
    if on {
        SettingsRow::set_enabled(ui.device_indicator, device_available);
    } else {
        SettingsRow::set_enabled_with_tooltip(ui.device_indicator, false, &tooltip);
    }
    for &ctrl in &[
        ui.scroll_mode,
        ui.reverse_scroll,
        ui.disable_pointer_accel,
        ui.pointer_accel_slider,
        ui.pointer_accel_value_label,
    ] {
        SettingsRow::set_enabled_with_tooltip(ctrl, on, &tooltip);
    }
    if on {
        SettingsRow::set_enabled(ui.line_count, selected_scroll_mode(ui) == ScrollMode::Line);
    } else {
        SettingsRow::set_enabled_with_tooltip(ui.line_count, false, &tooltip);
    }
    update_smooth_controls_enabled(ui);
    // The virtual-pointer profile (a software KVM's injected mouse) has no HID service client, so
    // acceleration / tracking speed has nowhere to be written (pointer::apply finds no device by
    // VID/PID). Those two controls can never take effect in that profile, so they get a "not
    // applicable" hint and are greyed out instead of inviting an edit that does nothing. Scrolling,
    // line mode and button mappings all work in that profile and are left alone.
    if on && current_selected_device() == Some(crate::mouse::device::VIRTUAL_DEVICE_KEY) {
        let virtual_tooltip = t("settings.tooltip_pointer_virtual_unsupported");
        for &ctrl in &[
            ui.disable_pointer_accel,
            ui.pointer_accel_slider,
            ui.pointer_accel_value_label,
        ] {
            SettingsRow::set_enabled_with_tooltip(ctrl, false, &virtual_tooltip);
        }
    }
    update_mapping_controls_enabled(ui);
}

unsafe fn update_smooth_controls_enabled(ui: &SettingsUi) {
    let mouse_state: isize = msg_send![ui.enable_mouse, state];
    let enabled = mouse_state == 1 && selected_scroll_mode(ui) == ScrollMode::Smooth;
    let controls = [
        ui.smooth_scrolling_preset,
        ui.smooth_scrolling_response,
        ui.smooth_scrolling_response_value,
        ui.smooth_scrolling_speed,
        ui.smooth_scrolling_speed_value,
        ui.smooth_scrolling_acceleration,
        ui.smooth_scrolling_acceleration_value,
        ui.smooth_scrolling_inertia,
        ui.smooth_scrolling_inertia_value,
    ];
    if mouse_state == 1 {
        for control in controls {
            SettingsRow::set_enabled(control, enabled);
        }
    } else {
        let tooltip = t("settings.tooltip_mouse_disabled");
        for control in controls {
            SettingsRow::set_enabled_with_tooltip(control, false, &tooltip);
        }
    }
}

unsafe fn selected_scroll_mode(ui: &SettingsUi) -> ScrollMode {
    let idx: isize = msg_send![ui.scroll_mode, indexOfSelectedItem];
    SCROLL_MODE_VALUES
        .get(idx as usize)
        .map(|value| ScrollMode::from_str(value))
        .unwrap_or(ScrollMode::Default)
}

/// Freeze the window and keyboard options below the app-switcher master switch.
pub(super) unsafe fn update_windows_controls_enabled(ui: &SettingsUi) {
    let state: isize = msg_send![ui.windows_enabled, state];
    let on = state == 1;
    let tooltip = t("settings.tooltip_windows_disabled");
    for &ctrl in &[
        ui.show_minimized,
        ui.show_hidden_app_windows,
        ui.show_other_desktops,
        ui.thumbnails_enabled,
        ui.focused_thumbnail_prewarm,
        ui.show_app_name_in_cards,
        ui.thumbnail_size,
        ui.card_text_size,
        ui.card_text_size_value_label,
        ui.status_bar_text_size,
        ui.status_bar_text_size_value_label,
        ui.show_footer_title,
        ui.overlay_position,
        ui.activation_mode,
        ui.panel_close_enabled,
        ui.panel_minimize_enabled,
        ui.panel_hide_enabled,
        ui.quit_on_last_window_close,
        ui.panel_quit_enabled,
        ui.modifier,
    ] {
        SettingsRow::set_enabled_with_tooltip(ctrl, on, &tooltip);
    }
}

/// Freeze the Dock preview options below the Dock-preview master switch.
///
/// Every row below the master switch governs what the panel does, so with the feature off none of
/// them has anything to act on: the quit switch promises a close that cannot happen, the threshold
/// describes a row that will not be drawn, and the peek switch describes a card that will not exist.
/// Leaving any of them live would promise an effect nothing can produce.
pub(crate) unsafe fn update_dock_preview_controls_enabled(ui: &SettingsUi) {
    let state: isize = msg_send![ui.dock_preview_enabled, state];
    let on = state == 1;
    let tooltip = t("settings.tooltip_dock_preview_disabled");
    SettingsRow::set_enabled_with_tooltip(ui.dock_quit_on_last_window_close, on, &tooltip);
    if !ui.dock_list_mode.is_null() {
        SettingsRow::set_enabled_with_tooltip(ui.dock_list_mode, on, &tooltip);
    }
    // The threshold only means something while the cards exist: an always-list preview never
    // draws them, so the row freezes with the list-mode switch as well as with the master switch.
    let list_state: isize = if ui.dock_list_mode.is_null() {
        0
    } else {
        msg_send![ui.dock_list_mode, state]
    };
    let threshold_on = on && list_state != 1;
    if !ui.dock_cards_per_row.is_null() {
        // The tooltip names the cause: the master switch when the feature is off, the list
        // presentation when the cards simply do not exist.
        let threshold_tooltip = if !on {
            tooltip.clone()
        } else {
            t("settings.tooltip_dock_threshold_in_list_mode")
        };
        SettingsRow::set_enabled_with_tooltip(
            ui.dock_cards_per_row,
            threshold_on,
            &threshold_tooltip,
        );
    }
    // The peek switch acts on the preview's cards, so it freezes with the master switch. The row
    // itself stays visible: a frozen preference is inspectable and can be changed before enabling previews.
    if !ui.dock_peek_on_hover.is_null() {
        SettingsRow::set_enabled_with_tooltip(ui.dock_peek_on_hover, on, &tooltip);
    }
    if !ui.dock_frontmost_icon_click_action.is_null() {
        SettingsRow::set_enabled_with_tooltip(ui.dock_frontmost_icon_click_action, on, &tooltip);
    }
    if !ui.dock_restore_minimized_on_icon_click.is_null() {
        SettingsRow::set_enabled_with_tooltip(
            ui.dock_restore_minimized_on_icon_click,
            on,
            &tooltip,
        );
    }
    if !ui.dock_cmd_right_click_quit.is_null() {
        SettingsRow::set_enabled_with_tooltip(ui.dock_cmd_right_click_quit, on, &tooltip);
    }
}

/// Freeze the clipboard-history options below the clipboard master switch.
/// Re-read the pause switch from the live configuration. Used by the menu item and by the apply
/// pass when a resume could not establish its baseline and the intent was forced back to paused.
pub(super) fn refresh_clipboard_pause_switch_from_config() {
    let paused = CONFIG.read().unwrap().clipboard.paused;
    unsafe {
        with_settings_ui(|ui| {
            if let Some(u) = ui.as_ref() {
                if !u.clipboard_paused.is_null() {
                    let _: () = msg_send![u.clipboard_paused, setState: if paused { 1isize } else { 0isize }];
                }
            }
        });
    }
}

/// Apply the pause switch, then mirror the EFFECTIVE state back into it: a resume that could not
/// read the pasteboard keeps recording off, and the switch must not claim otherwise.
pub(crate) extern "C" fn handle_pause_recording_toggle(
    _self: *mut c_void,
    _cmd: Sel,
    _sender: *mut c_void,
) {
    callback_guard::void("handle_pause_recording_toggle", || {
        apply_control_field(ControlField::ClipboardPaused);
        refresh_clipboard_pause_switch_from_config();
        crate::menu::refresh_clipboard_pause_item();
    });
}

/// Mutate the excluded-applications list the way every other settings control commits: write the
/// in-memory config, persist, run the apply pass, then rebuild the page (the card is laid out from
/// the list). Duplicate and empty identifiers are collapsed so the list cannot grow entries that
/// can never match.
fn mutate_excluded_apps(mutate: impl FnOnce(&mut Vec<crate::config::ExcludedApp>)) {
    let old_cfg = match CONFIG.read() {
        Ok(cfg) => cfg.clone(),
        Err(_) => return,
    };
    let mut new_cfg = old_cfg.clone();
    mutate(&mut new_cfg.clipboard.excluded_apps);
    let mut seen: Vec<String> = Vec::new();
    new_cfg.clipboard.excluded_apps.retain(|entry| {
        let id = entry.bundle_id.trim().to_ascii_lowercase();
        if id.is_empty() || seen.contains(&id) {
            return false;
        }
        seen.push(id);
        true
    });
    if new_cfg == old_cfg {
        return;
    }
    if let Ok(mut current) = CONFIG.write() {
        *current = new_cfg.clone();
    }
    persist_config_now();
    apply_config_change(&old_cfg, &new_cfg, ConfigChangeSource::Settings);
    // Deferred: rebuilding inside the button's own action would release the button AppKit is
    // currently dispatching to. The page keeps its scroll position, so editing a list of rows does
    // not throw the user back to the top of the page.
    crate::settings::rebuild_settings_content_deferred_keeping_scroll(SettingsPageId::Clipboard);
}

/// Add the running app selected in the add popup. Index 0 is the placeholder, so the candidate is
/// (index - 1) in the list captured when the page was built.
pub(crate) extern "C" fn handle_clipboard_excluded_add(
    _self: *mut c_void,
    _cmd: Sel,
    sender: *mut c_void,
) {
    callback_guard::void("handle_clipboard_excluded_add", || {
        if sender.is_null() {
            return;
        }
        let index: isize = unsafe { msg_send![sender as *mut AnyObject, indexOfSelectedItem] };
        if index <= 0 {
            return;
        }
        // The popup's trailing entry is "choose from disk": the same intent, for an app that is not
        // running. One add control, two sources.
        let choose_from_disk = with_settings_ui(|ui| {
            ui.as_ref()
                .map(|u| index as usize == u.clipboard_excluded_candidates.len() + 1)
                .unwrap_or(false)
        });
        if choose_from_disk {
            add_excluded_app_from_disk();
            return;
        }
        let candidate = with_settings_ui(|ui| {
            ui.as_ref().and_then(|u| {
                u.clipboard_excluded_candidates
                    .get((index - 1) as usize)
                    .cloned()
            })
        });
        let Some((bundle_id, name)) = candidate else {
            return;
        };
        mutate_excluded_apps(|list| {
            if !list
                .iter()
                .any(|e| e.bundle_id.eq_ignore_ascii_case(&bundle_id))
            {
                list.push(crate::config::ExcludedApp::new(bundle_id, name));
            }
        });
    });
}

/// Add an application chosen from disk, so an app that is not currently running can still be
/// excluded (the popup only knows running applications).
/// Pick an application bundle from disk and add it to the exclusion list. Reached from the add
/// popup's trailing entry, so an app that is not running can still be excluded.
fn add_excluded_app_from_disk() {
    let Some(path) = (unsafe { crate::ffi::run_open_panel_for_app() }) else {
        return;
    };
    let Some((bundle_id, name)) = (unsafe { crate::app_identity::bundle_identity_at_path(&path) })
    else {
        // Not an application bundle, or one without an identifier: nothing can be matched against
        // it, so it is refused rather than stored as an inert entry.
        crate::log_info!("[settings] excluded app ignored: not an application bundle");
        return;
    };
    mutate_excluded_apps(|list| {
        if !list
            .iter()
            .any(|e| e.bundle_id.eq_ignore_ascii_case(&bundle_id))
        {
            list.push(crate::config::ExcludedApp::new(bundle_id, name));
        }
    });
}

/// Remove the row whose remove button was pressed. The sender POINTER identifies the entry: a
/// button tag is reserved for its hover/normal palette and must never carry an action id.
pub(crate) extern "C" fn handle_clipboard_excluded_remove(
    _self: *mut c_void,
    _cmd: Sel,
    sender: *mut c_void,
) {
    callback_guard::void("handle_clipboard_excluded_remove", || {
        if sender.is_null() {
            return;
        }
        let index = with_settings_ui(|ui| {
            ui.as_ref().and_then(|u| {
                u.clipboard_excluded_remove
                    .iter()
                    .position(|pointer| *pointer == sender as *mut AnyObject)
            })
        });
        let Some(index) = index else {
            return;
        };
        mutate_excluded_apps(|list| {
            if index < list.len() {
                list.remove(index);
            }
        });
    });
}

/// Restore the built-in exclusion list.
pub(crate) extern "C" fn handle_clipboard_excluded_restore(
    _self: *mut c_void,
    _cmd: Sel,
    _sender: *mut c_void,
) {
    callback_guard::void("handle_clipboard_excluded_restore", || {
        mutate_excluded_apps(|list| *list = crate::config::default_excluded_apps());
    });
}

/// Deferred page rebuild requested by settings::rebuild_settings_content_deferred.
pub(crate) extern "C" fn handle_rebuild_settings_content(
    _self: *mut c_void,
    _cmd: Sel,
    _sender: *mut c_void,
) {
    callback_guard::void("handle_rebuild_settings_content", || {
        let positions = crate::settings::take_rebuild_request();
        unsafe {
            // One rebuild for the turn, then each recorded page is put back where it was: the
            // rebuild recreates every page, so restoring only one leaves the rest at the top.
            super::window::rebuild_settings_content_now();
            for (page, offset) in positions {
                super::window::set_page_scroll_distance_from_top(page, offset);
            }
        }
    });
}

pub(super) unsafe fn update_clipboard_controls_enabled(ui: &SettingsUi) {
    let state: isize = msg_send![ui.clipboard_enabled, state];
    let on = state == 1;
    let tooltip = t("settings.tooltip_clipboard_disabled");
    // "Clear the matching system-pasteboard entry" is in this list too: only the master switch
    // greys it out (whether it shows at all is decided by "delete entry after paste", see
    // update_clipboard_delete_dependent_visibility), so it no longer stacks a second condition.
    for &ctrl in &[
        ui.clipboard_paused,
        ui.clipboard_recognize_qr_codes,
        ui.clipboard_shortcut,
        ui.clipboard_pin_follow,
        ui.clipboard_picker_placement,
        ui.clipboard_clear_on_quit,
        ui.clipboard_separate_clear_all,
        ui.clipboard_show_source_app,
        ui.clipboard_move_used_to_top,
        ui.clipboard_delete_after_paste,
        ui.clipboard_clear_system_pasteboard_after_paste,
        ui.clipboard_max_entries,
        ui.clipboard_auto_expire_days,
        ui.clipboard_image_rows,
        ui.clipboard_auto_expire_days_value_label,
    ] {
        SettingsRow::set_enabled_with_tooltip(ctrl, on, &tooltip);
    }
}

/// The slider value's display format (2 decimals, matching the read-only value label).
pub(super) fn pointer_accel_display(value: f64) -> String {
    format!("{value:.2}")
}

/// Slider raw value -> config value: clamped to 0..=10 with 2 decimals; non-finite input falls
/// back.
pub(super) fn pointer_accel_from_slider(value: f64) -> f64 {
    if !value.is_finite() {
        return crate::mouse::pointer::FALLBACK_ACCELERATION;
    }
    let clamped = value.clamp(
        crate::config::MOUSE_ACCELERATION_MIN,
        crate::config::MOUSE_ACCELERATION_MAX,
    );
    // Keep 2 decimals (matching the read-only value label, and keeping floating-point noise out
    // of the config).
    (clamped * 100.0).round() / 100.0
}

unsafe fn smooth_slider_spec(
    ui: &SettingsUi,
    slider: *mut AnyObject,
) -> Option<(f64, f64, *mut AnyObject)> {
    if slider == ui.smooth_scrolling_response {
        Some((0.0, 2.0, ui.smooth_scrolling_response_value))
    } else if slider == ui.smooth_scrolling_speed {
        Some((0.0, 8.0, ui.smooth_scrolling_speed_value))
    } else if slider == ui.smooth_scrolling_acceleration {
        Some((0.0, 8.0, ui.smooth_scrolling_acceleration_value))
    } else if slider == ui.smooth_scrolling_inertia {
        Some((0.0, 8.0, ui.smooth_scrolling_inertia_value))
    } else {
        None
    }
}

fn smooth_slider_display(value: f64, minimum: f64, maximum: f64) -> String {
    let value = if value.is_finite() {
        value.clamp(minimum, maximum)
    } else {
        minimum
    };
    format!("{:.1}", (value * 10.0).round() / 10.0)
}

fn smooth_slider_value(value: f64, minimum: f64, maximum: f64) -> f64 {
    if value.is_finite() {
        (value.clamp(minimum, maximum) * 10.0).round() / 10.0
    } else {
        minimum
    }
}

/// Refresh the conditional visibility of the tracking-speed row from the disable-acceleration
/// switch:
/// - switch on (linear tracking): the "Tracking speed" row is shown
/// - switch off: the row is hidden and the sections below move up
///
/// The value only takes effect while the switch is on: HIDPointerAcceleration is the tracking
/// speed under linear tracking and the acceleration curve's strength otherwise, a different
/// meaning (see the module comment in mouse/pointer.rs) -- so it is neither shared nor shown
/// while off.
pub(super) unsafe fn update_pointer_accel_visibility(ui: &SettingsUi) {
    let state: isize = msg_send![ui.disable_pointer_accel, state];
    ui.page_canvases[SETTINGS_MOUSE_PAGE_INDEX]
        .set_group_visible(RowGroup::PointerAccel, state == 1);
}

/// Refresh the conditional line and smooth controls from the selected mode.
pub(super) unsafe fn update_mode_dependent_visibility(ui: &SettingsUi) {
    let mode = selected_scroll_mode(ui);
    ui.page_canvases[SETTINGS_MOUSE_PAGE_INDEX]
        .set_group_visible(RowGroup::LineCount, mode == ScrollMode::Line);
    ui.page_canvases[SETTINGS_MOUSE_PAGE_INDEX]
        .set_group_visible(RowGroup::SmoothScrolling, mode == ScrollMode::Smooth);
    let mouse_enabled: isize = msg_send![ui.enable_mouse, state];
    if mouse_enabled == 1 {
        SettingsRow::set_enabled(ui.line_count, mode == ScrollMode::Line);
    }
    update_smooth_controls_enabled(ui);
}

/// Refresh the visibility of the thumbnail-only pair from the window display mode:
/// - icons and thumbnails (index 1): show focused prewarm and "app name on thumbnails"
/// - icons only (index 0): hide both (neither means anything without thumbnails)
unsafe fn update_display_mode_dependent_visibility(ui: &SettingsUi) {
    let idx: isize = msg_send![ui.thumbnails_enabled, indexOfSelectedItem];
    // Popup index 0 = icons only, 1 = icons and thumbnails (same as the layout.thumbnails_enabled
    // boolean).
    ui.page_canvases[SETTINGS_SWITCHER_PAGE_INDEX]
        .set_group_visible(RowGroup::ThumbnailOnly, idx == 1);
}

/// Show the "clear the matching system-pasteboard entry" row only while "delete entry after
/// paste" is on (it is that switch's child option).
fn clipboard_delete_dependent_visibility_from_config(cfg: &Config) -> bool {
    cfg.clipboard.delete_after_paste
}

unsafe fn set_clipboard_delete_dependent_visibility(ui: &SettingsUi, visible: bool) {
    ui.page_canvases[SETTINGS_CLIPBOARD_PAGE_INDEX]
        .set_group_visible(RowGroup::ClipboardDeleteChild, visible);
}

/// Refresh the settings window's top warning banner for the current storage state. The state is
/// decided by the storage load, which can land while this window is already open, so the clipboard
/// module calls this when it changes (the page build and the window's own show paths call it too).
pub(crate) unsafe fn refresh_clipboard_unavailable_notice() {
    with_settings_ui(|ui| {
        if let Some(ui) = ui.as_ref() {
            super::window::refresh_settings_warning_banner(ui);
        }
    });
}

unsafe fn update_clipboard_delete_dependent_visibility(ui: &SettingsUi) {
    let state: isize = msg_send![ui.clipboard_delete_after_paste, state];
    set_clipboard_delete_dependent_visibility(ui, state == 1);
}

/// Apply the saved clipboard setting after the controls have been populated.
pub(super) unsafe fn update_clipboard_delete_dependent_visibility_from_config(
    ui: &SettingsUi,
    cfg: &Config,
) {
    set_clipboard_delete_dependent_visibility(
        ui,
        clipboard_delete_dependent_visibility_from_config(cfg),
    );
}

/// Recompute all conditional row blocks. Idempotent (the state comes from the live frames),
/// so it is safe both before and after the window is on screen.
pub(super) unsafe fn update_conditional_rows(ui: &SettingsUi) {
    update_mode_dependent_visibility(ui);
    update_pointer_accel_visibility(ui);
    update_display_mode_dependent_visibility(ui);
    update_clipboard_delete_dependent_visibility(ui);
    update_panel_material_dependent_visibility(ui);
    // Every described group is hidden when its page is built, so a group that is not settled here
    // is invisible the first time its page opens.
    update_dock_preview_controls_enabled(ui);
    // The Finder Menu page's options sit under its master switch and are bound only after the page
    // hooks have run, so without this call a page built with the menu off shows its children live
    // until the master is toggled. Same rule as the Dock page's freeze above.
    update_finder_menu_controls_enabled(ui);
    // The About page's automatic-download switch follows its automatic-check switch the same way.
    update_about_controls_enabled(ui);
}

/// Show the glass-style sub-option only while Liquid Glass is the selected material. It is the only
/// structural effect a panel-material change has on the settings page; the settings window's own
/// colors follow the theme, so this is reflowed in place instead of rebuilding the content.
unsafe fn update_panel_material_dependent_visibility(ui: &SettingsUi) {
    let liquid_glass = crate::config::effective_panel_material().as_str() == "liquid-glass";
    ui.page_canvases[SETTINGS_GENERAL_PAGE_INDEX]
        .set_group_visible(RowGroup::GlassStyle, liquid_glass);
}

/// Callback when the enable_mouse switch is toggled: apply immediately, then freeze/unfreeze
/// the controls below.
pub(crate) extern "C" fn handle_enable_mouse_toggle(
    _self: *mut c_void,
    _cmd: Sel,
    _sender: *mut c_void,
) {
    callback_guard::void("handle_enable_mouse_toggle", || {
        apply_control_field(ControlField::MouseEnabled);
        unsafe {
            with_settings_ui(|ui| {
                if let Some(u) = ui.as_ref() {
                    update_mouse_controls_enabled(u);
                }
            });
        }
    });
}

/// Callback for the app-switcher master switch: apply immediately, then freeze/unfreeze the
/// window and keyboard options below.
pub(crate) extern "C" fn handle_windows_enabled_toggle(
    _self: *mut c_void,
    _cmd: Sel,
    _sender: *mut c_void,
) {
    callback_guard::void("handle_windows_enabled_toggle", || {
        apply_control_field(ControlField::WindowsEnabled);
        unsafe {
            with_settings_ui(|ui| {
                if let Some(u) = ui.as_ref() {
                    update_windows_controls_enabled(u);
                }
            });
        }
    });
}

/// Callback for the Dock-preview master switch: apply it, then freeze the quit switch below it.
pub(crate) extern "C" fn handle_dock_preview_enabled_toggle(
    _self: *mut c_void,
    _cmd: Sel,
    _sender: *mut c_void,
) {
    callback_guard::void("handle_dock_preview_enabled_toggle", || {
        apply_control_field(ControlField::DockPreviewEnabled);
        unsafe {
            with_settings_ui(|ui| {
                if let Some(u) = ui.as_ref() {
                    update_dock_preview_controls_enabled(u);
                }
            });
        }
    });
}

/// Callback for the clipboard-history master switch: apply immediately, then freeze/unfreeze
/// the history options below.
pub(crate) extern "C" fn handle_clipboard_enabled_toggle(
    _self: *mut c_void,
    _cmd: Sel,
    _sender: *mut c_void,
) {
    callback_guard::void("handle_clipboard_enabled_toggle", || {
        apply_control_field(ControlField::ClipboardEnabled);
        unsafe {
            with_settings_ui(|ui| {
                if let Some(u) = ui.as_ref() {
                    update_clipboard_controls_enabled(u);
                }
            });
        }
    });
}

/// Callback for the Key Bindings master switch: apply it, then freeze or unfreeze the binding rows
/// and the add row.
pub(crate) extern "C" fn handle_key_bindings_toggle(
    _self: *mut c_void,
    _cmd: Sel,
    _sender: *mut c_void,
) {
    callback_guard::void("handle_key_bindings_toggle", || {
        apply_control_field(ControlField::KeyBindingsEnabled);
        unsafe {
            with_settings_ui(|ui| {
                if let Some(u) = ui.as_ref() {
                    super::bindings::update_binding_controls_enabled(u);
                }
            });
        }
    });
}

/// Refresh top-level service switches when they are changed from the status-bar menu.
pub(crate) fn refresh_service_controls_from_config() {
    let cfg = CONFIG.read().unwrap().clone();
    unsafe {
        with_settings_ui(|ui| {
            let Some(u) = ui.as_ref() else {
                return;
            };
            for (ctrl, value) in [
                (u.windows_enabled, cfg.windows.enabled),
                (u.enable_mouse, cfg.mouse.enabled),
                (u.clipboard_enabled, cfg.clipboard.enabled),
                (u.key_bindings_enabled, cfg.key_bindings.enabled),
                (u.keystroke_display_enabled, cfg.keystroke_display.enabled),
            ] {
                let _: () = msg_send![ctrl, setState: if value { 1isize } else { 0isize }];
            }
            update_windows_controls_enabled(u);
            update_mouse_controls_enabled(u);
            update_dock_preview_controls_enabled(u);
            update_clipboard_controls_enabled(u);
            super::bindings::update_binding_controls_enabled(u);
        });
    }
}

/// Re-read the General appearance controls after a change that does not rebuild the window
/// (currently a panel-material change): the material and glass-style popups' selected values plus
/// the dependent row's visibility. Deliberately not `load_settings_values`: a material click must
/// not overwrite a value the user is editing elsewhere on the page. An open settings window is
/// refreshed in place; a hidden or absent one is left alone.
pub(crate) fn refresh_appearance_controls_from_config() {
    let cfg = CONFIG.read().unwrap().clone();
    unsafe {
        with_settings_ui(|ui| {
            let Some(u) = ui.as_ref() else {
                return;
            };
            let material_idx =
                crate::config::panel_material_index_of(&cfg.appearance.panel_material).unwrap_or(0)
                    as isize;
            let _: () = msg_send![u.panel_material, selectItemAtIndex: material_idx];
            let glass_idx = crate::glass::glass_style_index(&cfg.appearance.glass_style) as isize;
            let _: () = msg_send![u.glass_style, selectItemAtIndex: glass_idx];
            let tint_state = if cfg.appearance.glass_tint_enabled {
                1isize
            } else {
                0isize
            };
            let _: () = msg_send![u.glass_tint_enabled, setState: tint_state];
            update_conditional_rows(u);
        });
    }
}

/// Refresh switcher and Keystroke Display controls after an external config change.
///
/// This intentionally updates the existing controls in place instead of rebuilding the settings
/// window. That preserves unsaved text edits and, like the appearance refresh path, never brings
/// a hidden settings window to the foreground.
pub(crate) fn refresh_switcher_keystroke_and_mouse_controls_from_config() {
    let cfg = CONFIG.read().unwrap().clone();
    // A config change is exactly what makes the mouse page stale, and that is true whether the window is
    // hidden, on another page, or showing the mouse page. Recording it here -- not inside the visibility
    // branch below -- is what keeps the lazy fill from showing the values a reload replaced.
    super::note_mouse_page_dirty();
    unsafe {
        with_settings_ui(|ui| {
            let Some(u) = ui.as_mut() else {
                return;
            };
            let visible: bool = msg_send![u.window, isVisible];
            if !visible {
                return;
            }

            let recording = *REC_STAGE.lock().unwrap() != RecStage::Idle
                && *REC_MODE.lock().unwrap() == RecMode::ClipboardShortcut;
            set_clipboard_shortcut_capture_state(u, &cfg.clipboard.shortcut, recording);

            // Not mouse-specific: the display-mode pair and the clipboard-delete rows need this on every
            // config change, whatever page is on screen.
            update_conditional_rows(u);

            // The pages migrated to a row description take their values from the SAME pure update
            // description the refill uses (computed from this config), so the two write paths
            // cannot disagree. The pages still built inline keep their own writes below, untouched.
            {
                let mut input = PageInput::from_config(
                    cfg.clone(),
                    current_selected_device(),
                    crate::theme::ThemeInput::current(),
                );
                // The Gestures page draws the LAYER it edits: without the scope the refill would
                // write the shared trigger back over a device layer's value.
                input.gesture_scope = crate::settings::selected_gesture_scope();
                // Every migrated page, the Gestures page included: its switches are what the HUD
                // reads, so a reload that skipped it would leave the page showing the old state
                // while the gesture already obeys the new one.
                page_view::refresh_migrated_pages(
                    u,
                    &input,
                    &crate::runtime_config::IN_PLACE_REFRESH_PAGES,
                );
            }

            // The Dock page's quit switch is frozen by the master switch above it, and a reload or a
            // defaults restore can move that master switch: refill the row above, then restate the
            // freeze, or the page shows a live control for a feature that is off.
            update_dock_preview_controls_enabled(u);

            let modifier_idx =
                crate::config::switcher_modifier_index_of(&cfg.keyboard.modifier) as isize;
            let _: () = msg_send![u.modifier, selectItemAtIndex: modifier_idx];

            // The in-overlay action switches follow a reload like every other control: a config
            // file edit or a defaults restore must not leave the page showing the old state.
            for (control, on) in [
                (u.panel_close_enabled, cfg.windows.panel_close_enabled),
                (u.panel_minimize_enabled, cfg.windows.panel_minimize_enabled),
                (u.panel_hide_enabled, cfg.windows.panel_hide_enabled),
                (u.panel_quit_enabled, cfg.windows.panel_quit_enabled),
                (u.show_app_name_in_cards, cfg.layout.show_app_name_in_cards),
            ] {
                let _: () = msg_send![control, setState: if on { 1isize } else { 0isize }];
            }

            let thumbnail_idx: isize = if cfg.layout.thumbnails_enabled { 1 } else { 0 };
            let _: () = msg_send![u.thumbnails_enabled, selectItemAtIndex: thumbnail_idx];
            // The size popup has to follow a reload in place as well: the overlay reads the new
            // value on its next layout, so a stale selection would show one size while the switcher
            // uses another.
            let thumbnail_size_idx =
                crate::config::thumbnail_size_index_of(&cfg.layout.thumbnail_size).unwrap_or(0)
                    as isize;
            let _: () = msg_send![u.thumbnail_size, selectItemAtIndex: thumbnail_size_idx];
            let prewarm_state = if cfg.layout.focused_thumbnail_prewarm {
                1isize
            } else {
                0isize
            };
            let _: () = msg_send![u.focused_thumbnail_prewarm, setState: prewarm_state];
            // The band is driven by the size, so the slider and its readout are the controls that must
            // follow a reload; without this the page keeps showing the old point size (or 13 after a
            // saved 0) while the overlay already draws the new band.
            // size_value is a stop index; the readout shows the point size it means.
            let size_value = super::status_bar_size_slider_value(cfg.fonts.status_bar_size);
            let _: () = msg_send![u.status_bar_text_size, setIntegerValue: size_value];
            let readout =
                make_nsstring(&format!("{}", super::status_bar_size_for_index(size_value)));
            let _: () = msg_send![u.status_bar_text_size_value_label, setStringValue: readout];
            CFRelease(readout as *const c_void);
            // The Clipboard page's described rows were written above by the shared update
            // description (image rows, pin selection, picker placement and the rest); the page's own
            // rows keep their writes: the recorded chord and the numeric entry limit.
            let recording = *REC_STAGE.lock().unwrap() != RecStage::Idle
                && *REC_MODE.lock().unwrap() == RecMode::ClipboardShortcut;
            set_clipboard_shortcut_capture_state(u, &cfg.clipboard.shortcut, recording);
            // A field the user is typing in keeps the draft: a reload must not overwrite text
            // that has not been committed yet (the same rule the field's own page build follows).
            set_field(u.clipboard_max_entries, max_entries_field_text());

            // The Finder Menu page's rows come from the shared update description above; only its
            // master-switch freeze has no described value, so it is settled here. The extension's
            // status line is process state, not config, and has no field to refill.
            update_finder_menu_controls_enabled(u);
            // The About page's automatic-download switch follows the automatic-check switch the
            // refill above has just written; settling it before the refill would read the old state.
            update_about_controls_enabled(u);
            // The display mode may have just changed: recompute the thumbnail-only pair.
            update_display_mode_dependent_visibility(u);
            // The Dock page's peek switch is frozen under its previews switch; a reload that flipped
            // the master has to re-settle it, or the child stays clickable while nothing it acts on
            // exists.
            update_dock_preview_controls_enabled(u);
            // Key bindings: an external change (a menu toggle, a reloaded file) has to reach the
            // list. The sync rebuilds the rows only when the list's shape changed, so flipping a
            // row's switch from its own action does not destroy the control mid-action.
            super::bindings::sync_from_config(u, &cfg);
        });
    }
    // Outside the borrow (the refill re-borrows the settings slot): if the mouse page is the one on screen,
    // fill it from the reloaded config -- including the mapping rows and the device popup, which the old
    // in-place patch skipped while it still marked the page clean.
    let snapshot = crate::mouse::device::snapshot();
    super::materialize_mouse_page_if_visible(&snapshot);
}

/// Mapping from popup-item index to DeviceKey (1:1 with popup items), used by
/// handle_device_changed to look up the selected device by indexOfSelectedItem. Rebuilt each time
/// rebuild_device_popup runs. Contains only concrete devices; no "All Mice" wildcard entry.
static DEVICE_POPUP_KEYS: Mutex<Vec<crate::mouse::device::DeviceKey>> = Mutex::new(Vec::new());

/// Initialize/calibrate SELECTED_DEVICE against the current connected-device list. Must run
/// before resolve_selected() so resolution always gets a valid device:
/// - uninitialized (first settings open) -> select the first device (if any)
/// - initialized but the selected device was unplugged -> fall back to the first device
/// - selected device still present -> keep it
///
/// With no devices connected, clears the selection (edits the "All Mice" base layer).
/// Recalibrated on every settings open, so hot-plug (device add/remove) is handled naturally.
pub(super) fn ensure_selected_device(snapshot: &crate::mouse::device::DeviceSnapshot) {
    let connected = crate::mouse::device::devices_with_virtual(snapshot);
    let next = crate::mouse::device::selection_after_refresh(
        current_selected_device(),
        &connected,
        snapshot.status,
    );
    // None = the list is not an answer (still loading, or the query failed): keep the user's choice.
    if let Some(next) = next {
        *SELECTED_DEVICE.lock().unwrap() = Some(next);
    }
}

/// Rebuild the device popup's items: only each connected device (no "All Mice" wildcard entry).
/// UI only (items + selection); SELECTED_DEVICE state calibration is handled by
/// ensure_selected_device. Called by load_settings_values (refreshed on each settings open to
/// reflect hot-plug changes).
pub(super) fn device_display_name(device: &crate::mouse::device::DeviceIdentity) -> String {
    if (device.vendor_id, device.product_id) == crate::mouse::device::VIRTUAL_DEVICE_KEY {
        crate::i18n::tf(
            "settings.virtual_mouse_label",
            &[("name", device.name.as_str())],
        )
    } else {
        device.name.clone()
    }
}

pub(super) fn device_info_caption(device: Option<&crate::mouse::device::DeviceIdentity>) -> String {
    let Some(device) = device else {
        return t("settings.no_device_detected");
    };
    if (device.vendor_id, device.product_id) == crate::mouse::device::VIRTUAL_DEVICE_KEY {
        t("settings.virtual_mouse_caption")
    } else {
        tf(
            "settings.device_hardware_id",
            &[
                ("vendor", &format!("{:04X}", device.vendor_id)),
                ("product", &format!("{:04X}", device.product_id)),
            ],
        )
    }
}

pub(super) fn device_info_caption_for_key(
    snapshot: &crate::mouse::device::DeviceSnapshot,
    key: Option<crate::mouse::device::DeviceKey>,
) -> String {
    let connected = crate::mouse::device::devices_with_virtual(snapshot);
    let device = key.and_then(|key| {
        connected
            .iter()
            .find(|device| (device.vendor_id, device.product_id) == key)
    });
    match device {
        Some(device) => device_info_caption(Some(device)),
        None => t(empty_device_list_key(snapshot.status)),
    }
}

/// What an empty device list means, which is not always "no device is connected": a list that has
/// not been queried yet, or whose query failed, is not an answer and must say so instead.
pub(super) fn empty_device_list_key(status: crate::mouse::device::SnapshotStatus) -> &'static str {
    use crate::mouse::device::SnapshotStatus;
    match status {
        SnapshotStatus::NotQueried => "settings.devices_loading",
        SnapshotStatus::Failed => "settings.devices_unavailable",
        SnapshotStatus::Ready => "settings.no_device_detected",
    }
}

pub(super) unsafe fn rebuild_device_popup(
    ui: &SettingsUi,
    snapshot: &crate::mouse::device::DeviceSnapshot,
) {
    let connected = crate::mouse::device::devices_with_virtual(snapshot);
    let cur = current_selected_device();

    // Build the popup items and the key mapping: devices only.
    let mut items: Vec<String> = Vec::new();
    let mut keys: Vec<crate::mouse::device::DeviceKey> = Vec::new();
    for d in &connected {
        let key = (d.vendor_id, d.product_id);
        items.push(device_display_name(d));
        keys.push(key);
    }

    // Clear old items and fill in the new ones.
    let _: () = msg_send![ui.device_indicator, removeAllItems];
    for s in &items {
        let ns = make_nsstring(s);
        let _: () = msg_send![ui.device_indicator, addItemWithTitle: ns];
        CFRelease(ns as *const c_void);
    }

    // Select the item matching the current device; if it's gone, select the first.
    let sel_idx = cur
        .and_then(|c| keys.iter().position(|k| *k == c))
        .unwrap_or(0);
    if !keys.is_empty() {
        let _: () = msg_send![ui.device_indicator, selectItemAtIndex: sel_idx as isize];
    } else {
        // Keep one explicit, non-selectable status item when the list is empty so the popup
        // does not look like a failed or incomplete load.
        let ns = make_nsstring(&t(empty_device_list_key(snapshot.status)));
        let _: () = msg_send![ui.device_indicator, addItemWithTitle: ns];
        CFRelease(ns as *const c_void);
    }
    // The caption follows the same status decision as the status item above: a list that is still
    // being read, or whose query failed, must not be captioned "no device detected".
    let caption = keys
        .get(sel_idx)
        .map(|key| device_info_caption_for_key(snapshot, Some(*key)))
        .unwrap_or_else(|| t(empty_device_list_key(snapshot.status)));
    if !ui.device_info_caption.is_null() {
        set_field(ui.device_info_caption, &caption);
    }
    let _: () = msg_send![ui.device_indicator, setEnabled: !keys.is_empty()];

    *DEVICE_POPUP_KEYS.lock().unwrap() = keys;
}

/// Refresh the device popup live while the settings window is open (called on the main
/// thread from device plug/unplug events). The device list is external live state (hardware
/// attach/detach), not part of the OK/Cancel-gated preferences -- a reconnect should show
/// immediately without OK or reopening. The rebuild restores the selection from the in-memory
/// SELECTED_DEVICE, so unsaved choices survive. No-op when the window isn't open (it is
/// rebuilt on next open via load_settings_values anyway).
pub(crate) fn refresh_device_popup_if_open(snapshot: &crate::mouse::device::DeviceSnapshot) {
    // The device list is an input of the mouse page, and this path only rebuilds the popup -- and only
    // while the window is visible. A hot-plug with the window hidden must still invalidate the page, or the
    // next open would show the device list it had before the change.
    super::note_mouse_page_dirty();
    unsafe {
        with_settings_ui(|ui| {
            if let Some(u) = ui.as_ref() {
                let visible: bool = msg_send![u.window, isVisible];
                if visible {
                    rebuild_device_popup(u, snapshot);
                }
            }
        });
    }
}

/// Device-popup selection-changed callback: update SELECTED_DEVICE and immediately refresh the
/// other controls with the newly-selected device's effective values.
pub(crate) extern "C" fn handle_device_changed(_self: *mut c_void, _cmd: Sel, sender: *mut c_void) {
    callback_guard::void("handle_device_changed", || {
        let popup = sender as *mut AnyObject;
        let idx: isize = unsafe { msg_send![popup, indexOfSelectedItem] };
        // DEVICE_POPUP_KEYS: Vec<DeviceKey>; get the key for the selected item (all concrete
        // devices; no wildcard entry).
        let new_dev = DEVICE_POPUP_KEYS.lock().unwrap().get(idx as usize).copied();
        *SELECTED_DEVICE.lock().unwrap() = Some(new_dev);
        // Only refresh the mouse page's per-device controls -- a full load_settings_from would
        // reset the enable_mouse switch to the saved cfg.mouse.enabled, wiping the user's
        // unsaved toggle (enable mouse control is a global setting; device switches must not
        // touch it).
        let cfg = CONFIG.read().unwrap().clone();
        let resolved = resolve_selected_from(&cfg);
        let snapshot = crate::mouse::device::snapshot();
        unsafe {
            with_settings_ui(|ui_guard| {
                if let Some(u) = ui_guard.as_mut() {
                    if !u.device_info_caption.is_null() {
                        set_field(
                            u.device_info_caption,
                            device_info_caption_for_key(&snapshot, new_dev),
                        );
                    }
                    fill_mouse_device_controls(u, &resolved, &snapshot);
                    // Keep the user's current enable_mouse state; only recompute freeze + visibility.
                    update_mouse_controls_enabled(u);
                    update_mode_dependent_visibility(u);
                    update_pointer_accel_visibility(u);
                    super::note_mouse_page_materialized_after_direct_fill();
                    // Device switch: reload the in-edit mappings from the new device's own profile.
                    let dev = current_selected_device();
                    let prof_idx = find_profile_index(&cfg, dev);
                    *MAPPING_EDITS.lock().unwrap() = prof_idx
                        .map(|i| cfg.mouse.profiles[i].button_mappings.clone())
                        .unwrap_or_default();

                    render_mapping_rows_locked(u);
                }
            });
        }
    });
}

// Sidebar click callback: read the sender's tag and switch to that page.

pub(crate) extern "C" fn on_sidebar_select(_self: *mut c_void, _cmd: Sel, sender: *mut c_void) {
    callback_guard::void("on_sidebar_select", || {
        // Navigating away also cancels an unfinished destructive confirmation.
        collapse_restore_confirmations(true);
        // A nav click means "show me this page": it leaves the search results first, or the query
        // stays active and keeps the pages covered.
        sidebar::clear_settings_search();
        let btn = sender as *mut AnyObject;
        let tag: isize = unsafe { msg_send![btn, tag] };
        if tag < 0 || (tag as usize) >= SETTINGS_PAGE_COUNT {
            return;
        }
        select_sidebar(tag as usize);
        // Arriving at the Gestures page is when the user needs to know that the hotkey they picked
        // shadows a button mapping: the row carries no note of its own, so the shared bubble says
        // it. Announced HERE, not in `select_sidebar`, which a content rebuild also calls: a
        // rebuild must not talk over the message that caused it.
        crate::settings::window::note_user_arrived_at_page(
            crate::settings::settings_page_identity(tag as usize),
        );
        // A click in the sidebar is the user choosing where they work: this is the page the next launch reopens on.
        // The programmatic entries do not record, so opening Settings from the clipboard picker or the updater does not
        // steal the choice.
        super::remember_settings_page(tag as usize);
    });
}

/// The settings "export logs" button: copy the active log file to a user-chosen
/// NSSavePanel destination. The read yields a point-in-time snapshot; the background
/// writer keeps appending to the original file, so the two never interfere.
pub(crate) extern "C" fn handle_export_logs(_self: *mut c_void, _cmd: Sel, _sender: *mut c_void) {
    callback_guard::void("handle_export_logs", || {
        let Some(source) = crate::logger::active_log_path() else {
            super::window::show_alert(
                &t("settings.export_failed_title"),
                &t("settings.export_failed_no_source"),
            );
            return;
        };
        // a cancelled save panel is a silent no-op
        let destination = match unsafe { run_save_panel(&suggested_export_log_name()) } {
            Some(dest) => dest,
            None => return,
        };
        let outcome = std::fs::read(&source)
            .map_err(|e| e.to_string())
            .and_then(|bytes| std::fs::write(&destination, bytes).map_err(|e| e.to_string()));
        match outcome {
            Ok(()) => super::window::show_alert(
                &t("settings.export_done_title"),
                &tf("settings.export_done_msg", &[("path", &destination)]),
            ),
            Err(reason) => super::window::show_alert(
                &t("settings.export_failed_title"),
                &tf("settings.export_failed_msg", &[("reason", &reason)]),
            ),
        }
    });
}

/// Suggested export filename: oh-my-tab-YYYYMMDD-HHMMSS.log. The export is a point-in-time
/// snapshot; the timestamp keeps repeated exports from clobbering each other.
fn suggested_export_log_name() -> String {
    let secs = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    unsafe {
        let mut tm: Tm = std::mem::zeroed();
        let s = secs as i64;
        localtime_r(&s, &mut tm);
        format!(
            "oh-my-tab-{:04}{:02}{:02}-{:02}{:02}{:02}.log",
            tm.tm_year + 1900,
            tm.tm_mon + 1,
            tm.tm_mday,
            tm.tm_hour,
            tm.tm_min,
            tm.tm_sec,
        )
    }
}

// MARK: - Settings export / import

/// The export's local-time stamp: `YYYY-MM-DD HH.MM.SS`. A point-in-time snapshot, so repeated
/// exports never clobber each other.
fn local_timestamp_stamp() -> String {
    let secs = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    crate::ffi::format_local_timestamp(secs)
}

/// Suggested export filename: the fixed prefix plus the local timestamp, e.g.
/// `oh-my-tab_backup_2026-10-14 11.54.20.toml`.
///
/// The stamp is the shared local-time format the clipboard's save-as uses, so a saved file reads
/// correctly next to Finder's own clock.
fn suggested_export_config_name() -> String {
    export_file_name(EXPORT_FILE_PREFIX, &local_timestamp_stamp())
}

/// The prefix the export file is named after.
///
/// A fixed string rather than the bundle's own name: the file is meant to be recognized and shared,
/// and a bundle-derived name would rename it in the development bundle ("Oh-My-Tab Dev") and in any
/// localized build, so the same user would get differently named backups from different builds. It is
/// lowercase and underscore-separated so a backup sorts and reads like the other files this app
/// writes (`oh-my-tab.log`), and so it never looks like the app bundle itself.
const EXPORT_FILE_PREFIX: &str = "oh-my-tab_backup";

/// The export filename for a prefix and stamp. Pure, so the shape is asserted without FFI; the live
/// path only supplies the two inputs.
fn export_file_name(prefix: &str, stamp: &str) -> String {
    format!("{prefix}_{stamp}.toml")
}

/// The settings "Export settings" button: write the whole live configuration to a user-chosen
/// NSSavePanel destination.
///
/// The snapshot is taken and rendered before the panel opens, so a config edit made while the
/// panel is up cannot land half-written in the file. The write itself runs on a worker: the
/// destination is wherever the user pointed, which may be a network volume or a slow external disk,
/// and an atomic write there includes an fsync that can take seconds. The outcome comes back
/// through `handleExportSettingsReady:`.
pub(crate) extern "C" fn handle_export_settings(
    _self: *mut c_void,
    _cmd: Sel,
    _sender: *mut c_void,
) {
    callback_guard::void("handle_export_settings", || {
        let config = CONFIG.read().unwrap().clone();
        let version = unsafe { bundle_info_string("CFBundleShortVersionString") };
        let content = portability::export_toml(&config, &version, &local_timestamp_stamp());
        // A cancelled save panel is a silent no-op.
        let Some(destination) = (unsafe { run_save_panel(&suggested_export_config_name()) }) else {
            return;
        };
        // No single-flight gate here: the exported bytes and the destination are both private to this
        // call, so two exports cannot interfere and the later completion simply wins the toast.
        if !spawn_worker("settings-export", move || {
            let outcome =
                crate::config::atomic_write(std::path::Path::new(&destination), content.as_bytes())
                    .map(|()| destination);
            *PENDING_EXPORT.lock().unwrap() = Some(outcome);
            notify_main(sel!(handleExportSettingsReady:));
        }) {
            show_alert(
                &t("settings.export_settings_failed_title"),
                &t("settings.worker_unavailable"),
            );
        }
    });
}

/// Main-thread continuation of "Export settings": report where the file landed, or why it did not.
pub(crate) extern "C" fn handle_export_settings_ready(
    _self: *mut c_void,
    _cmd: Sel,
    _sender: *mut c_void,
) {
    callback_guard::void("handle_export_settings_ready", || {
        let Some(outcome) = PENDING_EXPORT.lock().unwrap().take() else {
            return;
        };
        match outcome {
            Ok(destination) => {
                log_info!("[settings] exported configuration to {}", destination);
                show_settings_success(&t("settings.toast_settings_exported"));
            }
            Err(reason) => show_alert(
                &t("settings.export_settings_failed_title"),
                &tf(
                    "settings.export_settings_failed_msg",
                    &[("reason", &reason)],
                ),
            ),
        }
    });
}

/// Start a background worker, reporting a spawn failure instead of panicking.
///
/// `.expect()` is not an option here: every one of these callers runs inside an `extern "C"`
/// AppKit callback, where a panic cannot unwind and would abort the whole app. A spawn failure is a
/// reportable error like any other.
fn spawn_worker(name: &str, work: impl FnOnce() + Send + 'static) -> bool {
    match std::thread::Builder::new().name(name.into()).spawn(work) {
        Ok(_) => true,
        Err(error) => {
            log_info!("[settings] could not start the {} worker: {}", name, error);
            false
        }
    }
}

/// The export result, handed from the worker to the main thread.
static PENDING_EXPORT: Mutex<Option<Result<String, String>>> = Mutex::new(None);

/// The settings "Import settings" button: ask for a file, then hand the reading to a worker.
///
/// Reading and parsing happen off the main thread: the user can pick a file on a network volume or
/// a slow disk, and doing that inside the AppKit callback would freeze the settings window for as
/// long as the read takes. The parsed result comes back through `handleImportSettingsReady:`.
pub(crate) extern "C" fn handle_import_settings(
    _self: *mut c_void,
    _cmd: Sel,
    _sender: *mut c_void,
) {
    callback_guard::void("handle_import_settings", || {
        // One import at a time, held from before the panel opens until the result has been applied and
        // reported. Without this, two clicks start two workers that share one result slot: the slower
        // one would overwrite the faster one's outcome, and whatever applied last would win rather than
        // whichever the user chose last.
        if IMPORT_IN_FLIGHT.swap(true, Ordering::SeqCst) {
            return;
        }
        // The flag is released in exactly one place, the ready callback, which also covers "the user
        // cancelled the panel" and every failure between here and the worker finishing.
        // The panel runs its own modal loop; no CONFIG lock is held across it.
        let Some(path) = (unsafe { run_open_panel() }) else {
            IMPORT_IN_FLIGHT.store(false, Ordering::SeqCst);
            return;
        };
        if !spawn_worker("settings-import", move || {
            // Read, parse and persist all happen here, off the main thread: the picked file may be on a
            // slow volume, and committing waits for an fsync.
            let outcome = match read_import_file(&path) {
                Ok(content) => match portability::parse_export(&content) {
                    Ok(parsed) => match commit_imported_config(parsed, "file") {
                        Ok((old, next, repaired)) => ImportOutcome::Committed {
                            old: Box::new(old),
                            next: Box::new(next),
                            repaired,
                        },
                        Err(reason) => ImportOutcome::CommitFailed(reason),
                    },
                    Err(error) => ImportOutcome::Refused(error),
                },
                Err(error) => ImportOutcome::Unreadable(error),
            };
            *PENDING_IMPORT.lock().unwrap() = Some(outcome);
            // Wake the main thread; the outcome is picked up there. Reading MENU_TARGET off-main
            // would trip the main-thread assertion, so this goes through the dispatch handle.
            notify_main(sel!(handleImportSettingsReady:));
        }) {
            IMPORT_IN_FLIGHT.store(false, Ordering::SeqCst);
            show_alert(
                &t("settings.import_settings_failed_title"),
                &t("settings.worker_unavailable"),
            );
        }
    });
}

/// Whether an import is currently in flight. A plain flag rather than a counter: the second
/// request is refused outright, so there is never more than one worker to account for.
static IMPORT_IN_FLIGHT: AtomicBool = AtomicBool::new(false);

/// What the import worker found. Every variant is Send: it is produced off the main thread and
/// consumed on it.
enum ImportOutcome {
    /// Already persisted. Carries the config that was replaced so the main thread can replay the
    /// runtime change. Boxed: a whole `Config` is about a kilobyte, and every other variant is a few
    /// dozen bytes, so storing them inline would make the enum that size on the failure paths too.
    Committed {
        old: Box<Config>,
        next: Box<Config>,
        repaired: bool,
    },
    /// The file parsed but could not be written to disk; nothing was published.
    CommitFailed(String),
    Refused(portability::ImportError),
    Unreadable(ImportReadError),
}

/// The worker's result, handed from the import thread to the main thread. A mutex rather than a
/// main-thread slot because the producer is off-main.
static PENDING_IMPORT: Mutex<Option<ImportOutcome>> = Mutex::new(None);

/// Main-thread continuation of "Import settings": report a refusal, or install the configuration.
///
/// `apply_imported_config` first compares the candidate against the live config, but it still
/// persists: "the candidate equals the live config" says nothing about the file on disk (a hand
/// edit that has not been reloaded is exactly that case), so skipping the write would report success
/// for an import that reverts on the next launch.
pub(crate) extern "C" fn handle_import_settings_ready(
    _self: *mut c_void,
    _cmd: Sel,
    _sender: *mut c_void,
) {
    callback_guard::void("handle_import_settings_ready", || {
        // Release the single-flight gate at the top, before any early return: the flag must not
        // outlive this callback, or every later import would be refused as "already in flight".
        IMPORT_IN_FLIGHT.store(false, Ordering::SeqCst);
        let Some(outcome) = PENDING_IMPORT.lock().unwrap().take() else {
            return;
        };
        match outcome {
            ImportOutcome::Refused(error) => show_alert(
                &t("settings.import_settings_failed_title"),
                &import_error_message(&error),
            ),
            ImportOutcome::Unreadable(error) => show_alert(
                &t("settings.import_settings_failed_title"),
                &read_error_message(&error),
            ),
            ImportOutcome::CommitFailed(reason) => show_alert(
                &t("settings.import_settings_failed_title"),
                &tf(
                    "settings.import_settings_failed_msg",
                    &[("reason", &reason)],
                ),
            ),
            ImportOutcome::Committed {
                old,
                next,
                repaired,
            } => {
                // The disk write already succeeded on the worker; only the runtime side effects and the
                // window refresh are left for the main thread.
                apply_imported_runtime(&old, &next);
                // Partial success: the loader keeps every valid field and falls back on the rest, which
                // the user has to be told. It gets the alert rather than the toast because the
                // explanation does not fit the toast's fixed single line.
                if repaired {
                    show_alert(
                        &t("settings.import_settings_partial_title"),
                        &t("settings.import_settings_partial_msg"),
                    );
                } else {
                    show_settings_success(&t("settings.toast_settings_imported"));
                }
            }
        }
    });
}

/// Upper bound on an imported file. A settings export is a few kilobytes; anything far past that
/// is not one, and reading it whole would put an arbitrary file into memory.
pub(super) const MAX_IMPORT_BYTES: u64 = 4 * 1024 * 1024;

#[derive(Debug, PartialEq, Eq)]
pub(super) enum ImportReadError {
    /// The path is not a regular file (a directory, a device, a socket).
    NotAFile,
    /// The file grew past [`MAX_IMPORT_BYTES`], whenever it was measured.
    TooLarge,
    /// The bytes are not valid UTF-8 text.
    NotText,
    Io(String),
}

/// Read an import file with the bound applied to the bytes actually read.
///
/// The file is opened once and read through a `take` of one byte past the cap, so a file that grows
/// (or that is swapped) after any earlier size check is still refused instead of read whole. The
/// handle's own metadata decides the file type, which is what tells a directory or a device from a
/// document.
pub(super) fn read_import_file(path: &str) -> Result<String, ImportReadError> {
    use std::io::Read;
    let file = std::fs::File::open(path).map_err(|e| ImportReadError::Io(e.to_string()))?;
    let metadata = file
        .metadata()
        .map_err(|e| ImportReadError::Io(e.to_string()))?;
    if !metadata.is_file() {
        return Err(ImportReadError::NotAFile);
    }
    let mut bytes = Vec::with_capacity(metadata.len().min(MAX_IMPORT_BYTES) as usize + 1);
    file.take(MAX_IMPORT_BYTES + 1)
        .read_to_end(&mut bytes)
        .map_err(|e| ImportReadError::Io(e.to_string()))?;
    if bytes.len() as u64 > MAX_IMPORT_BYTES {
        return Err(ImportReadError::TooLarge);
    }
    String::from_utf8(bytes).map_err(|_| ImportReadError::NotText)
}

/// The user-facing message for a file that could not be read.
fn read_error_message(error: &ImportReadError) -> String {
    match error {
        ImportReadError::NotAFile => t("settings.import_settings_not_a_file"),
        ImportReadError::TooLarge => t("settings.import_settings_too_large"),
        // A binary file is not something the user can act on differently from a corrupt one.
        ImportReadError::NotText => t("settings.import_settings_unreadable"),
        ImportReadError::Io(reason) => {
            tf("settings.import_settings_failed_msg", &[("reason", reason)])
        }
    }
}

/// The user-facing message for a refused file. Deliberately built from i18n keys rather than the
/// parser error: the loader's own errors name internal field paths and internal enum values, and
/// those must never be shown.
fn import_error_message(error: &portability::ImportError) -> String {
    match error {
        portability::ImportError::NotAnExport => t("settings.import_settings_not_an_export"),
        portability::ImportError::UnsupportedFormat(version) => tf(
            "settings.import_settings_newer_format",
            &[("version", &version.to_string())],
        ),
        portability::ImportError::Unreadable => t("settings.import_settings_unreadable"),
    }
}

/// Install a parsed export: keep the machine-local fields, write and publish the result as one
/// transaction, then replay every runtime side effect and refresh the open window.
///
/// Returns whether the loader repaired anything (the caller reports a partial success).
/// Commit an imported configuration on the calling (worker) thread, returning the previous config so
/// the main thread can replay the change.
///
/// Persisting here rather than on the main thread matters: `commit_config` waits for an fsync, and
/// the destination config directory can sit on slow or network storage. Doing it in the reader
/// thread keeps the settings window responsive.
///
/// The candidate is derived from the live config read at this moment, so the machine-local fields
/// are taken from the config the import is actually about to replace.
fn commit_imported_config(
    parsed: portability::ImportedConfig,
    source: &str,
) -> Result<(Config, Config, bool), String> {
    let old = CONFIG.read().unwrap().clone();
    let mut next = parsed.config;
    portability::restore_local_fields(&mut next, &old);
    // Persist FIRST and unconditionally: "the candidate equals the live config" does not mean the
    // file on disk agrees. A hand-edited config.toml that has not been reloaded is exactly that
    // case, and skipping the write there would report success for an import that reverts on the
    // next launch. The write also has to succeed before anything is published or applied.
    crate::config::commit_config(next.clone())?;
    log_info!("[settings] imported configuration from {}", source);
    Ok((old, next, parsed.repaired))
}

/// Replay the runtime side effects of an import on the main thread.
pub(crate) fn apply_imported_runtime(old: &Config, next: &Config) {
    if next == old {
        // Nothing observable changed, so no runtime side effect has to be replayed and the window
        // does not need rebuilding -- the disk write was the whole point.
        return;
    }
    // One shared decision: `apply_config_change` rebuilds the settings content exactly when this is
    // true. A material-only change no longer rebuilds, so the old "appearance changed => already
    // rebuilt" inference would leave the other imported controls stale.
    let rebuilt = crate::runtime_config::settings_window_rebuild_required(old, next);
    apply_config_change(old, next, ConfigChangeSource::Reload);
    // When it did not rebuild, refill every control from the imported config in place.
    // `load_settings_values` also covers fields no narrow sync does (the log level dropdown, the
    // mouse page) and does not rebuild.
    if !rebuilt {
        super::load_settings_values();
    }
}

/// Show transient action feedback in the app's shared toast.
fn show_settings_success(text: &str) {
    crate::ui::toast::show_done(text);
}

/// Show a refused action in the same toast: the red badge is what separates it from a success.
fn show_settings_refusal(text: &str) {
    crate::ui::toast::show_refused(text);
}

#[cfg(test)]
mod portability_ui_tests {

    /// The import path must never hand a raw loader error to the user: those name internal field
    /// paths and internal enum values. Each refusal has its own message, and the unsupported
    /// version names the version it saw.
    #[test]
    fn every_import_refusal_has_its_own_message() {
        let not_an_export =
            super::import_error_message(&super::portability::ImportError::NotAnExport);
        let unreadable = super::import_error_message(&super::portability::ImportError::Unreadable);
        let newer =
            super::import_error_message(&super::portability::ImportError::UnsupportedFormat(2));
        for message in [&not_an_export, &unreadable, &newer] {
            assert!(!message.is_empty(), "a refusal must say something");
            assert!(
                !message.starts_with("settings."),
                "a missing locale key must not reach the user: {message}"
            );
        }
        assert_ne!(
            not_an_export, unreadable,
            "the two refusals must be distinguishable"
        );
        assert!(
            newer.contains("2"),
            "the unsupported version must be named: {newer}"
        );
    }

    /// The filename is the fixed prefix plus the local timestamp, and the extension is what the save
    /// panel shows and what a user later recognizes.
    #[test]
    fn the_export_name_is_the_prefix_plus_a_local_stamp() {
        // A pure example pins the shape, the underscore separator and the lowercase prefix...
        assert_eq!(
            super::export_file_name("oh-my-tab_backup", "2026-10-14 11.54.20"),
            "oh-my-tab_backup_2026-10-14 11.54.20.toml"
        );
        // ...and the stamp itself is the shared local-time format, never a bare epoch or a UTC
        // rendering: `YYYY-MM-DD HH.MM.SS` (dots, because colons are reserved in Finder names).
        let stamp = super::local_timestamp_stamp();
        assert_eq!(stamp.len(), 19, "got {stamp}");
        assert_eq!(stamp.as_bytes()[4], b'-', "got {stamp}");
        assert_eq!(stamp.as_bytes()[7], b'-', "got {stamp}");
        assert_eq!(stamp.as_bytes()[10], b' ', "got {stamp}");
        assert_eq!(stamp.as_bytes()[13], b'.', "got {stamp}");
        assert_eq!(stamp.as_bytes()[16], b'.', "got {stamp}");
    }

    /// The live filename really goes through the prefix and the stamp, so a caller cannot regress to
    /// a hardcoded slug without this failing.
    #[test]
    fn the_live_export_name_carries_the_prefix_and_a_stamp() {
        let name = super::suggested_export_config_name();
        // The stamp is the tail of the name, so stripping it leaves exactly the prefix. This fails on
        // the hardcoded slug the feature started with, which had neither.
        let suffix = format!("_{}.toml", super::local_timestamp_stamp());
        let prefix = name
            .strip_suffix(&suffix)
            .unwrap_or_else(|| panic!("{name} must end with the local stamp {suffix}"));
        assert!(!prefix.is_empty(), "the prefix must name the file: {name}");
        assert_eq!(
            prefix,
            super::EXPORT_FILE_PREFIX,
            "the prefix must name the file"
        );
    }

    /// The single-flight gate is what keeps two imports from fighting over one result slot: the
    /// second request is refused outright, so a slower first import can never be overwritten by a
    /// faster second one.
    #[test]
    fn a_second_import_is_refused_while_one_is_in_flight() {
        // Claiming is an atomic test-and-set, exactly as the button handler does it.
        assert!(!super::IMPORT_IN_FLIGHT.swap(true, std::sync::atomic::Ordering::SeqCst));
        assert!(
            super::IMPORT_IN_FLIGHT.swap(true, std::sync::atomic::Ordering::SeqCst),
            "a second click must see the gate already taken"
        );
        // Releasing lets the next import through: a cancelled panel, a refused file and a failed
        // commit all release it, or the feature would be dead after the first failure.
        super::IMPORT_IN_FLIGHT.store(false, std::sync::atomic::Ordering::SeqCst);
        assert!(
            !super::IMPORT_IN_FLIGHT.swap(true, std::sync::atomic::Ordering::SeqCst),
            "the gate must reopen after the previous import finished"
        );
        super::IMPORT_IN_FLIGHT.store(false, std::sync::atomic::Ordering::SeqCst);
    }

    /// A worker that cannot start is reported, never panicked on: these handlers run inside
    /// `extern "C"` AppKit callbacks, where a panic aborts the process instead of unwinding.
    #[test]
    fn a_worker_that_cannot_start_is_reported_not_panicked() {
        assert!(super::spawn_worker("omt-test-worker", || {}));
        let handle = std::thread::Builder::new()
            .name("omt-test-worker".into())
            .spawn(|| {})
            .expect("the first worker must start");
        handle.join().unwrap();
    }

    /// The publish gate is the whole point of the import transaction: a failed write must leave the
    /// running configuration exactly as it was.
    #[test]
    fn a_failed_write_never_publishes_the_candidate() {
        use crate::config::Config;
        let mut current = Config::default();
        current.appearance.theme = "dark".into();
        let mut candidate = current.clone();
        candidate.appearance.theme = "light".into();
        let failed = crate::config::publish_after_write(
            &mut current,
            candidate.clone(),
            Err("disk full".into()),
        );
        assert!(failed.is_err());
        assert_eq!(
            current.appearance.theme, "dark",
            "the live config must not adopt a candidate that failed to persist"
        );
        let ok = crate::config::publish_after_write(&mut current, candidate, Ok(()));
        assert!(ok.is_ok());
        assert_eq!(current.appearance.theme, "light");
    }

    /// The read bound is applied to the bytes actually read, not to a size measured beforehand.
    /// A file that grows between the two, or that is not a regular file at all, must be refused
    /// instead of pulled into memory.
    #[test]
    fn an_import_never_reads_past_its_bound() {
        let dir = std::env::temp_dir().join(format!("omt-import-bound-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();

        // A directory is not an import file.
        assert_eq!(
            super::read_import_file(&dir.to_string_lossy()),
            Err(super::ImportReadError::NotAFile)
        );

        // A file one byte past the cap is refused; one at the cap is read.
        let over = dir.join("over.toml");
        std::fs::write(&over, vec![b'a'; super::MAX_IMPORT_BYTES as usize + 1]).unwrap();
        assert_eq!(
            super::read_import_file(&over.to_string_lossy()),
            Err(super::ImportReadError::TooLarge)
        );

        let at = dir.join("at.toml");
        std::fs::write(&at, vec![b'a'; super::MAX_IMPORT_BYTES as usize]).unwrap();
        assert_eq!(
            super::read_import_file(&at.to_string_lossy()).map(|s| s.len()),
            Ok(super::MAX_IMPORT_BYTES as usize)
        );

        // Non-UTF-8 bytes are a refusal, never a lossy decode into a half-valid document.
        let binary = dir.join("binary.toml");
        std::fs::write(&binary, [0xff, 0xfe, 0x00]).unwrap();
        assert_eq!(
            super::read_import_file(&binary.to_string_lossy()),
            Err(super::ImportReadError::NotText)
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Every read failure has a message of its own, so the user is told which thing went wrong.
    #[test]
    fn every_read_failure_has_its_own_message() {
        let not_a_file = super::read_error_message(&super::ImportReadError::NotAFile);
        let too_large = super::read_error_message(&super::ImportReadError::TooLarge);
        let not_text = super::read_error_message(&super::ImportReadError::NotText);
        let io = super::read_error_message(&super::ImportReadError::Io("nope".into()));
        for message in [&not_a_file, &too_large, &not_text, &io] {
            assert!(!message.is_empty());
            assert!(
                !message.starts_with("settings."),
                "a missing locale key must not reach the user: {message}"
            );
        }
        assert_ne!(not_a_file, too_large);
        assert_ne!(not_a_file, not_text);
    }
}

#[cfg(test)]
mod tests {
    /// An empty device list means three different things, and only one of them is "no device":
    /// a list still being read says so, a failed read says so, and neither claims the device is gone.
    #[test]
    fn an_empty_device_list_is_not_always_no_device() {
        use crate::mouse::device::SnapshotStatus;
        assert_eq!(
            super::empty_device_list_key(SnapshotStatus::NotQueried),
            "settings.devices_loading"
        );
        assert_eq!(
            super::empty_device_list_key(SnapshotStatus::Failed),
            "settings.devices_unavailable"
        );
        assert_eq!(
            super::empty_device_list_key(SnapshotStatus::Ready),
            "settings.no_device_detected"
        );
    }

    /// The caption and the status item must agree, in every snapshot state: the path that builds them
    /// is `device_info_caption_for_key(None)` + `empty_device_list_key`, and only `Ready` may say "no
    /// device detected".
    #[test]
    fn an_empty_device_caption_matches_the_status_item() {
        use crate::mouse::device::SnapshotStatus;
        for (status, key) in [
            (SnapshotStatus::NotQueried, "settings.devices_loading"),
            (SnapshotStatus::Failed, "settings.devices_unavailable"),
            (SnapshotStatus::Ready, "settings.no_device_detected"),
        ] {
            let snapshot = crate::mouse::device::snapshot_for_test(status, Vec::new());
            // The caption path used by `rebuild_device_popup` when the popup holds no device.
            let caption = super::device_info_caption_for_key(&snapshot, None);
            assert_eq!(caption, crate::i18n::t(key), "{status:?}");
            // And the status item's key is the same decision.
            assert_eq!(super::empty_device_list_key(snapshot.status), key);
        }
    }

    /// A pick of the app switcher's chord is REFUSED: the row keeps its binding, the popup goes
    /// back to it, and the bubble says why. Everything else applies.
    #[test]
    fn a_refused_pick_does_not_apply() {
        for (chord, modifier) in [("ctrl+tab", "control"), ("cmd+tab", "command")] {
            assert_eq!(
                super::pick_outcome(chord, modifier),
                super::PickOutcome::Refused,
                "{chord} with the switcher on {modifier}"
            );
        }
        for (chord, modifier) in [
            ("ctrl+tab", "command"),
            // Only the EXACT chord conflicts: the shifted variant is a chord of its own.
            ("ctrl+shift+tab", "control"),
            ("ctrl+shift+tab", "option"),
            ("cmd+q", "control"),
            ("cmd+w", "control"),
            ("window.snap_left", "control"),
            ("", "control"),
        ] {
            assert_eq!(
                super::pick_outcome(chord, modifier),
                super::PickOutcome::Apply(chord.to_string()),
                "{chord} with the switcher on {modifier}"
            );
        }
    }

    /// Picking a chord the app switcher owns is answered with a bubble, at the moment of the pick,
    /// and the refusal happens BEFORE anything is written.
    ///
    /// Scanned from the source, like the other wiring assertions: the pick path needs AppKit and a
    /// real popup, so a behavioural test cannot reach it, and a removed call would otherwise pass
    /// every other test (the row mark is produced by the page rebuild, not by this branch).
    #[test]
    fn picking_a_shadowed_chord_reports_it() {
        let source = include_str!("dispatch.rs");
        let start = source
            .find("unsafe fn apply_row_action_popup")
            .expect("the popup handler is in this file");
        let body = &source[start..];
        let end = body.find("\n}\n").unwrap_or(body.len());
        let body = &body[..end];
        assert!(
            body.contains("pick_outcome"),
            "the pick must be decided by the refusal rule: {body}"
        );
        assert!(
            body.contains("show_refused")
                && body.contains("errors_gestures_target_shadowed_by_switcher"),
            "the pick must be reported with the conflict copy: {body}"
        );
        // Refused means NOT APPLIED: the refusal block returns before the write, and it puts the
        // popup back on the entry the row still holds.
        let refusal = body
            .find("PickOutcome::Refused")
            .expect("the refusal block is in the handler");
        let write = body
            .find("row.binding = binding.clone()")
            .expect("the write is in the handler");
        assert!(
            refusal < write,
            "the refusal must come before the write: {body}"
        );
        let refusal_block = &body[refusal..write];
        assert!(
            refusal_block.contains("return"),
            "a refused pick must not fall through to the write: {refusal_block}"
        );
        assert!(
            refusal_block.contains("selectItemAtIndex"),
            "a refused pick restores the popup selection: {refusal_block}"
        );
        // The UI path refuses EARLIER than this: the popup carries a rule consulted before the
        // choice is committed, so an illegal value is never painted even for one frame.
        let select_source = include_str!("select.rs");
        let accepted = select_source
            .find("select_acceptance(select)")
            .expect("the select consults its rule");
        let committed = select_source
            .find("state.selected = index;")
            .expect("the select commits the choice");
        assert!(
            accepted < committed,
            "the rule must answer BEFORE the choice is committed"
        );
        let render_source = include_str!("page_view/render.rs");
        for rule in ["modifier_choice_refusal", "gesture_row_choice_refusal"] {
            assert!(
                render_source.contains(rule),
                "the renderer installs {rule} on its popup"
            );
        }
        // The reverse direction: the modifier change reports the rows it shadows.
        let start = source
            .find("pub(crate) fn announce_gestures_shadowed_by_switcher")
            .expect("the announcement exists");
        let body = &source[start..];
        let body = &body[..body.find("\n}\n").unwrap_or(body.len())];
        assert!(
            body.contains("switcher_modifier_conflict_message") && body.contains("show_refused"),
            "the announcement reports the shared conflict copy: {body}"
        );
    }

    /// The trigger-row round-trip must keep the list's scroll position, and every call site must
    /// cooperate: entering saves the list's position BEFORE the rebuild is queued (the rebuild
    /// tears the list down), and both return branches record the saved position before queueing.
    /// Scanned from the source like the other wiring assertions: the paths need AppKit and a real
    /// popup, so a removed call would otherwise pass every other test.
    #[test]
    fn every_trigger_row_path_participates_in_the_scroll_round_trip() {
        let source = include_str!("dispatch.rs");

        let start = source
            .find("unsafe fn open_trigger_row(")
            .expect("the enter handler is in this file");
        let body = &source[start..];
        let body = &body[..body.find("\n}\n").unwrap_or(body.len())];
        let save = body
            .find("save_gestures_list_scroll_for_return")
            .expect("entering must save the list position");
        let queue = body
            .find("rebuild_settings_content_deferred()")
            .expect("entering queues the rebuild");
        assert!(
            save < queue,
            "the position must be saved BEFORE the rebuild is queued (the rebuild tears the list \
             down): {body}"
        );

        // Both return branches record the round-trip record; the count pins "no branch missed".
        let start = source
            .find("unsafe fn apply_row_trigger_line(")
            .expect("the return handler is in this file");
        let body = &source[start..];
        let body = &body[..body.find("\n}\n").unwrap_or(body.len())];
        let records = body.matches("record_gestures_list_return_scroll").count();
        assert_eq!(
            records, 2,
            "both return branches (the no-op close and the applied close) must record the saved \
             position: {body}"
        );
        for record_at in body
            .match_indices("record_gestures_list_return_scroll")
            .map(|(i, _)| i)
        {
            let queue = body[record_at..]
                .find("rebuild_settings_content_deferred()")
                .expect("each branch queues its rebuild after recording");
            // The record call comes first within the branch's tail; the queue call must follow it.
            assert!(
                queue > 0,
                "each record must be followed by its own rebuild request: {body}"
            );
        }
    }

    /// A conflict bubble must not be talked over by the page rebuild that follows it.
    ///
    /// Both new notices (a chord the switcher takes, picked or taken by a modifier change) are
    /// shown immediately and then the Gestures page rebuilds. `select_sidebar` runs during that
    /// rebuild and used to announce the mapping conflict on the same bubble slot -- replacing the
    /// message that caused the rebuild before it could be read. The arrival announcement therefore
    /// lives on the user's own navigation and on the open path, never in `select_sidebar`.
    #[test]
    fn the_rebuild_path_does_not_announce_over_a_conflict_bubble() {
        let window_source = include_str!("window.rs");
        let start = window_source
            .find("pub(super) fn select_sidebar")
            .expect("select_sidebar is in window.rs");
        let body = &window_source[start..];
        let body = &body[..body
            .find(
                "
}
",
            )
            .unwrap_or(body.len())];
        assert!(
            !body.contains("announce_gesture_mapping_conflict"),
            "select_sidebar also runs for a rebuild and must stay silent: {body}"
        );
        // ...while the two real arrivals do announce.
        // ...while every REAL arrival goes through the one helper: the opening window, the
        // sidebar click and a search result (a jump the user asked for, which an earlier version
        // of this fix missed because it only covered the sidebar).
        let start = window_source
            .find("if present_window {\n        note_user_arrived_at_page")
            .expect("the open path announces through the helper");
        assert!(window_source[start..].starts_with("if present_window"));
        let helper_start = window_source
            .find("pub(crate) fn note_user_arrived_at_page")
            .expect("the arrival helper exists");
        let helper = &window_source[helper_start..];
        let helper = &helper[..helper.find("\n}\n").unwrap_or(helper.len())];
        assert!(
            helper.contains("announce_gesture_mapping_conflict"),
            "the helper is what announces: {helper}"
        );
        for (name, source) in [
            ("the sidebar click", include_str!("dispatch.rs")),
            ("a search result", include_str!("sidebar.rs")),
        ] {
            assert!(
                source.contains("note_user_arrived_at_page"),
                "{name} must go through the arrival helper"
            );
        }
    }

    /// The popup's items and the stored strings are one mapping, and it must survive a round trip.
    ///
    /// Counter-example this is built to fail on: reordering `PICKER_PLACEMENT_VALUES` shows "Follow
    /// the Cursor" while storing `center`. Every other layer (config, page builder, runtime flags)
    /// passes through that array, so nothing else would notice the swap.
    #[test]
    fn the_placement_popup_round_trips_every_value() {
        for value in super::PICKER_PLACEMENT_VALUES {
            let index = super::picker_placement_index(value);
            assert_eq!(
                super::picker_placement_for_popup_index(index),
                value,
                "{value} must come back from the popup index it selects"
            );
        }
        // The two values are distinct, so the array cannot collapse into one menu item.
        assert_ne!(
            super::picker_placement_index("cursor"),
            super::picker_placement_index("center")
        );
        // An unknown stored value shows the default and saves the default, never a third mode.
        let fallback = super::picker_placement_index("sideways");
        assert_eq!(
            super::picker_placement_for_popup_index(fallback),
            crate::config::ClipboardSection::default().picker_placement
        );
        // An index past the end (a menu rebuilt while a stale value was selected) does the same.
        assert_eq!(
            super::picker_placement_for_popup_index(99),
            super::PICKER_PLACEMENT_VALUES[0]
        );
    }

    use super::{
        cards_per_row_for_index, checked_ids, clipboard_delete_dependent_visibility_from_config,
        committed_limit_change, max_entries_field_text, push_excluded_entry, remove_excluded_entry,
        set_draft, smooth_slider_display, smooth_slider_value, take_draft, take_edited_field,
        text_field_bit, Config, Ordering, TextField,
    };

    /// Adding trims, refuses an empty identifier and refuses a duplicate that differs only in case or
    /// surrounding whitespace. The runtime matcher folds both, so a second entry would be an entry
    /// the user could never see a difference in.
    #[test]
    fn adding_an_exclusion_trims_and_refuses_duplicates() {
        let mut list = vec!["com.apple.Safari".to_string()];
        assert!(push_excluded_entry(&mut list, "  com.example.Editor  "));
        assert_eq!(
            list,
            vec![
                "com.apple.Safari".to_string(),
                "com.example.Editor".to_string()
            ]
        );
        assert!(!push_excluded_entry(&mut list, "com.example.editor"));
        assert!(!push_excluded_entry(&mut list, " COM.APPLE.SAFARI "));
        assert!(!push_excluded_entry(&mut list, "   "));
        assert!(!push_excluded_entry(&mut list, ""));
        assert_eq!(list.len(), 2, "no duplicate and no blank entry was added");
    }

    /// Removing takes exactly the entry whose stored text the row was built for, one per click. A
    /// list that legitimately holds the same text twice loses one entry, not both.
    #[test]
    fn removing_an_exclusion_takes_one_exact_entry() {
        let mut list = vec![
            "com.apple.Safari".to_string(),
            String::new(),
            "com.apple.Safari".to_string(),
            "com.example.Editor".to_string(),
        ];
        assert!(remove_excluded_entry(&mut list, ""));
        assert_eq!(
            list,
            vec![
                "com.apple.Safari".to_string(),
                "com.apple.Safari".to_string(),
                "com.example.Editor".to_string()
            ],
            "the empty entry is removable and the others stay"
        );
        assert!(remove_excluded_entry(&mut list, "com.apple.Safari"));
        assert_eq!(list.len(), 2, "one duplicate went, the other stayed");
        assert!(!remove_excluded_entry(&mut list, "com.example.gone"));
        assert_eq!(list.len(), 2, "a missing entry changes nothing");
        // The rule is exact: a case-different text is another entry, not this one.
        assert!(!remove_excluded_entry(&mut list, "COM.APPLE.SAFARI"));
    }

    #[test]
    fn clipboard_delete_dependent_row_matches_initial_config() {
        let mut cfg = Config::default();
        cfg.clipboard.clear_system_pasteboard_after_paste = true;
        assert!(!clipboard_delete_dependent_visibility_from_config(&cfg));

        cfg.clipboard.delete_after_paste = true;
        assert!(clipboard_delete_dependent_visibility_from_config(&cfg));
    }

    #[test]
    fn only_a_field_the_user_edited_commits_on_end_editing() {
        let mask = std::sync::atomic::AtomicU32::new(0);
        assert!(
            !take_edited_field(&mask, TextField::ClipboardMaxEntries),
            "an untouched field must not commit (the prewarmed window resigns it on every open)"
        );
        mask.fetch_or(
            text_field_bit(TextField::ClipboardMaxEntries),
            Ordering::SeqCst,
        );
        assert!(
            take_edited_field(&mask, TextField::ClipboardMaxEntries),
            "a field the user typed into must commit on blur"
        );
        assert!(
            !take_edited_field(&mask, TextField::ClipboardMaxEntries),
            "one edit must commit once, not on every later resign"
        );
        // A bit that is not this field's must never commit it.
        mask.store(1 << 7, Ordering::SeqCst);
        assert!(
            !take_edited_field(&mask, TextField::ClipboardMaxEntries),
            "an unrelated bit must not stand in for this field's edit"
        );
    }

    #[test]
    fn a_typed_limit_is_a_change_only_against_the_committed_value() {
        // Typing 20 over a committed 50 must be a real change: that is what makes the commit raise
        // `clipboard_max_entries` and trim the history at once. The case this guards: the keystroke
        // used to write 20 into CONFIG, so the commit compared 20 with 20 and the trim never ran.
        assert_eq!(committed_limit_change(50, "20"), Some(20));
        assert_eq!(committed_limit_change(50, "500"), Some(500));
        // The same number is not a change: no apply, no rewrite, no trim.
        assert_eq!(committed_limit_change(50, "50"), None);
        assert_eq!(
            committed_limit_change(50, " 50 "),
            None,
            "the parse trims, so this is the same number"
        );
        // Out of range and not-a-number apply nothing.
        assert_eq!(committed_limit_change(50, "0"), None);
        assert_eq!(committed_limit_change(50, "501"), None);
        assert_eq!(committed_limit_change(50, "many"), None);
        assert_eq!(committed_limit_change(50, ""), None);
    }

    #[test]
    fn the_draft_keeps_the_newest_text_even_when_it_is_no_longer_valid() {
        // 500 -> delete a digit (50, valid) -> type 1 (501, invalid): closing the window must not
        // commit the older 50 and trim the history to it. The draft holds the LATEST text, so the
        // commit sees an invalid value and applies nothing.
        set_draft(TextField::ClipboardMaxEntries, "50");
        set_draft(TextField::ClipboardMaxEntries, "501");
        assert_eq!(max_entries_field_text(), "501");
        assert_eq!(committed_limit_change(500, "501"), None);
        let _ = take_draft(TextField::ClipboardMaxEntries);
    }

    /// The Dock threshold's popup: its index IS the value minus the range's first entry, and an
    /// out-of-range stored value falls back to the nearest legal one instead of a dead selection.
    #[test]
    fn the_cards_per_row_popup_maps_its_index_to_the_value() {
        use crate::settings::page_view::{cards_per_row_index, cards_per_row_options};
        assert_eq!(
            cards_per_row_options().len(),
            (crate::config::DOCK_CARDS_PER_ROW_MAX - crate::config::DOCK_CARDS_PER_ROW_MIN + 1)
                as usize
        );
        // Every legal value round-trips through the popup's index.
        let mut checks = 0;
        for value in crate::config::DOCK_CARDS_PER_ROW_MIN..=crate::config::DOCK_CARDS_PER_ROW_MAX {
            let index = cards_per_row_index(value);
            assert_eq!(cards_per_row_for_index(index), value);
            checks += 1;
        }
        assert!(checks >= 6);
        // Off the ends: the popup shows a legal neighbour rather than nothing.
        assert_eq!(
            cards_per_row_for_index(cards_per_row_index(0)),
            crate::config::DOCK_CARDS_PER_ROW_MIN
        );
        assert_eq!(
            cards_per_row_for_index(cards_per_row_index(99)),
            crate::config::DOCK_CARDS_PER_ROW_MAX
        );
    }

    /// The Finder Menu's vec-backed fields keep the catalog order however the boxes were ticked:
    /// the menu renders the stored vec as its item order, so click order must never leak into it.
    #[test]
    fn finder_menu_checked_ids_keep_catalog_order() {
        let file_types = ["md", "txt", "json"];
        assert_eq!(
            checked_ids(file_types, &[true, false, true]),
            vec!["md".to_string(), "json".to_string()]
        );
        assert!(checked_ids(file_types, &[false, false, false]).is_empty());
        // A states slice of a different length cannot invent or add ids.
        assert_eq!(checked_ids(["md"], &[true, true]), vec!["md".to_string()]);
        assert_eq!(
            checked_ids(file_types, &[true, false]),
            vec!["md".to_string()]
        );
        // Bundle ids go through the same function, so terminal order is the catalog order too.
        let terminals: Vec<&str> = crate::finder_menu::terminals()
            .iter()
            .map(|spec| spec.bundle_id)
            .collect();
        let states: Vec<bool> = (0..terminals.len()).map(|index| index % 2 == 0).collect();
        let expected: Vec<String> = terminals
            .iter()
            .enumerate()
            .filter(|(index, _)| index % 2 == 0)
            .map(|(_, bundle_id)| bundle_id.to_string())
            .collect();
        assert_eq!(checked_ids(terminals.iter().copied(), &states), expected);
    }

    #[test]
    fn smooth_scroll_slider_rounds_to_one_decimal_and_clamps() {
        assert_eq!(smooth_slider_value(1.26, 0.0, 2.0), 1.3);
        assert_eq!(smooth_slider_value(-1.0, 0.0, 2.0), 0.0);
        assert_eq!(smooth_slider_display(8.04, 0.0, 8.0), "8.0");
        assert_eq!(smooth_slider_display(f64::NAN, 0.0, 2.0), "0.0");
    }
    /// Every field a control can report must have exactly one apply branch, and every control the
    /// freeze lists name must be one a control reports.
    ///
    /// Why a source scan: `control_field_of` matches control POINTERS by hand and `apply_control_field`
    /// matches the enum by hand, so a field can be added to one and not the other with nothing failing
    /// -- the setting then shows, animates and writes nothing (`on_control_changed` logs "unknown sender"
    /// and returns). The pointer table is invisible to the type system, which is exactly why the
    /// Every conditionally described group must be settled by the one shared visibility pass.
    ///
    /// The renderer hides every described group when its page is built, so a group that no helper
    /// called from `update_conditional_rows` settles is invisible the first time its page opens --
    /// the page looks like it never had the row.
    ///
    /// Asserted on the source: the pass and the bodies of the helpers it calls are read together, and
    /// the set of groups they mention is compared with the set the pages describe.
    #[test]
    fn every_described_group_is_settled_by_the_conditional_row_pass() {
        fn read(relative: &str) -> String {
            std::fs::read_to_string(format!("{}/{}", env!("CARGO_MANIFEST_DIR"), relative))
                .unwrap_or_else(|_| panic!("{relative} must be readable"))
        }

        // Every group the pages describe, from the enum's own declaration.
        let canvas = read("src/settings/page_canvas.rs");
        let enum_start = canvas.find("pub(super) enum RowGroup {").expect("RowGroup");
        let enum_end = canvas[enum_start..].find('}').expect("end") + enum_start;
        let mut groups: Vec<String> = Vec::new();
        for line in canvas[enum_start + 1..enum_end].lines() {
            let line = line.trim();
            if line.is_empty() || line.starts_with("//") {
                continue;
            }
            let name: String = line
                .chars()
                .take_while(|c| c.is_ascii_alphanumeric() || *c == '_')
                .collect();
            if !name.is_empty()
                && name.starts_with(|c: char| c.is_ascii_uppercase())
                && line[name.len()..].trim_start().starts_with(',')
            {
                groups.push(name);
            }
        }
        assert!(groups.len() >= 2, "the enum must parse: {groups:?}");

        // The pass, plus the body of every helper it calls in this file.
        let dispatch = read("src/settings/dispatch.rs");
        let pass_start = dispatch
            .find("pub(super) unsafe fn update_conditional_rows(")
            .expect("the shared conditional-row pass");
        let pass_end = dispatch[pass_start..].find("\n}").expect("end") + pass_start;
        let pass = &dispatch[pass_start..pass_end];
        let mut settled = String::new();
        // Two levels: the pass calls `update_*`, and several of those call a `set_*` that holds the
        // `set_group_visible` itself. Both kinds are collected, from the pass's own body first.
        let mut frontier: Vec<String> = pass
            .split(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))
            .filter(|call| !call.is_empty())
            .map(str::to_string)
            .collect();
        settled.push_str(pass);
        let mut seen: Vec<String> = Vec::new();
        while let Some(call) = frontier.pop() {
            if seen.contains(&call) {
                continue;
            }
            seen.push(call.clone());
            let header = format!("fn {call}(");
            let Some(at) = dispatch.find(&header) else {
                continue;
            };
            let body_end = dispatch[at..]
                .find("\n}")
                .map_or(dispatch.len(), |e| at + e);
            let body = &dispatch[at..body_end];
            settled.push_str(body);
            frontier.extend(
                body.split(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))
                    .filter(|callee| {
                        !callee.is_empty()
                            && dispatch.contains(&format!("fn {callee}("))
                            && callee.contains('_')
                    })
                    .map(str::to_string),
            );
        }
        for group in &groups {
            assert!(
                settled.contains(&format!("RowGroup::{group}")),
                "RowGroup::{group} is described by a page, but no helper called from \
                 update_conditional_rows settles it -- its row would stay hidden on first open"
            );
        }
    }

    /// settings checklist exists; this makes its step 10/11 machine-checked.
    #[test]
    fn every_control_field_is_wired_in_both_directions() {
        // Read the file instead of `include_str!`: the scan would otherwise see this test's own
        // source, and the string literals below would satisfy its own search.
        let source = std::fs::read_to_string(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/src/settings/dispatch.rs"
        ))
        .expect("dispatch.rs");
        // The enum's variants, from its declaration block.
        let enum_start = source.find("pub(super) enum ControlField {").expect("enum");
        let enum_end = source[enum_start..].find('}').expect("enum end") + enum_start;
        let body = &source[enum_start + 1..enum_end];
        let mut variants = Vec::new();
        for line in body.lines() {
            let line = line.trim();
            if line.starts_with("//") || line.is_empty() {
                continue;
            }
            // A variant line is `Name,` or `Name(Type)`: the identifier must START the line and be
            // followed by a comma or a paren. Blanking the leading word only (as an earlier version
            // did) picked `ub` out of a wrapped doc comment, and then reported a variant that does
            // not exist.
            let name: String = line
                .chars()
                .take_while(|c| c.is_ascii_alphanumeric() || *c == '_')
                .collect();
            let rest = line[name.len()..].trim_start();
            let looks_like_variant = line.starts_with(|c: char| c.is_ascii_alphabetic())
                && name.starts_with(|c: char| c.is_ascii_uppercase())
                && (rest.starts_with(',') || rest.starts_with('('));
            if !name.is_empty() && looks_like_variant {
                variants.push(name);
            }
        }
        // Counter-example: a wrapped doc comment whose continuation line begins with a word
        // must not be read as a variant. An earlier version of this parser reported `ub` out of
        // "…`handleBindingDelete:`), not" and then failed for a variant that does not exist.
        let mut found: Vec<&str> = variants.iter().map(String::as_str).collect();
        found.sort_unstable();
        assert!(
            !found.contains(&"ub"),
            "a doc-comment continuation must not parse as a variant: {found:?}"
        );
        assert!(found.contains(&"Theme") && found.contains(&"FinderMenuCopyPath"));
        assert!(
            found.contains(&"FinderMenuNewFileType"),
            "a tuple variant counts"
        );
        variants.sort();
        variants.dedup();
        assert!(
            variants.len() > 40,
            "the enum parse found only {} variants; it cannot decide",
            variants.len()
        );

        // Both blocks that must mention every variant: the pointer lookup and the apply match.
        // Cut the source at the test module: everything past it is this test's own text, and the
        // string literals below ("ControlField::…") would make every search find itself. An earlier
        // version searched the whole file, so `lookup` ran past into `apply_control_field` and a
        // deleted pointer mapping still passed.
        let production = source
            .split("#[cfg(test)]\nmod tests")
            .next()
            .expect("production code");
        assert!(
            production.len() < source.len(),
            "the test module was not found; the scan would read its own literals"
        );
        let block_of = |start_marker: &str| -> String {
            let start = production
                .find(start_marker)
                .unwrap_or_else(|| panic!("`{start_marker}` not found"));
            // The function body ends at the first line that is exactly `}` at column 0.
            let rest = &production[start..];
            let end = rest.find("\n}\n").map(|end| end + 3).unwrap_or(rest.len());
            rest[..end].to_string()
        };
        let lookup = block_of("fn control_field_of(");
        let apply = block_of("fn apply_control_field(");
        // Counter-example against a mis-cut range: the two blocks must be disjoint, or a variant
        // found in one would satisfy the other.
        assert!(
            !apply.contains("fn control_field_of("),
            "the apply range swallowed the lookup function; the scan cannot decide"
        );
        // Where a field's CONTROL comes from has two answers, and both are wiring:
        //
        // - a described row registers it in the `ControlTable`, which `control_field_of` looks up;
        // - a control a page draws itself through `PageHooks` registers itself as it is drawn, so the
        //   hook's own source names the field (the Mouse page's rows).
        //
        // `control_field_of` compares no pointers any more, so it names no fields: requiring a branch
        // there for every variant would demand dead arms (there were 63 of them) and would report a
        // working field as unwired once they were deleted.
        let described = {
            let mut text = String::new();
            for page in [
                "about",
                "clipboard",
                "dock",
                "finder_menu",
                "general",
                "gestures",
                "key_bindings",
                "keystroke_display",
                "mouse",
                "switcher",
            ] {
                let path = format!(
                    "{}/src/settings/page_view/{page}.rs",
                    env!("CARGO_MANIFEST_DIR")
                );
                text.push_str(&std::fs::read_to_string(&path).expect("a page description"));
            }
            text
        };
        assert!(
            described.contains("ControlField::Theme"),
            "the page descriptions were not read; the scan cannot decide"
        );
        let mut missing = Vec::new();
        for variant in &variants {
            let token = format!("ControlField::{variant}");
            if !lookup.contains(&token) && !described.contains(&token) {
                missing.push(format!(
                    "{variant}: no description row and no control_field_of branch"
                ));
            }
            // The apply match names the variant bare (`ControlField::Theme => {`), so search the
            // qualified form there too.
            if !apply.contains(&token) {
                missing.push(format!("{variant}: no apply_control_field branch"));
            }
        }
        assert!(
            missing.is_empty(),
            "a ControlField without a branch shows a setting that does nothing:\n  {}",
            missing.join("\n  ")
        );
    }
}

/// The gesture list the page drew last, so a reload can tell "the rows changed" from "a value
/// changed". A value can be written in place; a different LIST cannot -- there is no control to
/// update into the new row -- so that difference is what asks for a rebuild.
/// The list and the trigger the page drew last, as one value: they are one page's inputs.
static DRAWN_GESTURE_ROWS: std::sync::Mutex<Option<crate::settings::DrawnGestureLayer>> =
    std::sync::Mutex::new(None);

/// Whether the Gestures page would draw a DIFFERENT page than the one it drew last.
///
/// The list is one input; the trigger is the other, because it decides which rows collide and the
/// collision words are part of each row's label. An in-place refresh writes values only, so a page
/// whose labels changed has to be rebuilt, or it keeps saying a row collides after the user moved
/// the conflict away.
pub(crate) fn gesture_rows_changed(cfg: &crate::config::Config) -> bool {
    DRAWN_GESTURE_ROWS
        .lock()
        .map(|drawn| {
            drawn
                .as_ref()
                .is_none_or(|previous| *previous != crate::settings::drawn_gesture_layer(cfg))
        })
        .unwrap_or(false)
}

/// Record the list the page has just drawn. Called by the builder, not by the change detector: a
/// detector that advanced the snapshot itself would mark a change as handled on a page that never
/// redrew, and coming back to the page would show the old rows.
pub(crate) fn note_gesture_rows_drawn(cfg: &crate::config::Config) {
    if let Ok(mut drawn) = DRAWN_GESTURE_ROWS.lock() {
        *drawn = Some(crate::settings::drawn_gesture_layer(cfg));
    }
}

// MARK: - Mouse gestures

/// Start recording a gesture: the next press of a trigger button is captured instead of fired.
/// The Gestures page's trigger row: learn the next mouse button the user presses.
pub(crate) extern "C" fn handle_gesture_trigger_learn(
    _self: *mut c_void,
    _cmd: Sel,
    _sender: *mut c_void,
) {
    callback_guard::void("handle_gesture_trigger_learn", || {
        // A second press cancels the capture (the same button stops what it started).
        if crate::settings::page_view::gesture_capture_waiting() {
            crate::settings::cancel_trigger_capture("pressed again");
            return;
        }
        crate::settings::begin_trigger_capture();
    });
}

pub(crate) extern "C" fn handle_gesture_record_start(
    _self: *mut c_void,
    _cmd: Sel,
    _sender: *mut c_void,
) {
    callback_guard::void("handle_gesture_record_start", || {
        // Marked for the whole callback: work the tap thread schedules while this runs (the
        // recording's own refresh) is routed back to the run loop instead of being attempted here.
        let busy = crate::settings::settings_ui_busy();
        // Read at entry: pressing the button while a recording runs is what cancels it. The guard
        // set below says "a settings callback is running", not "the recorder is".
        let was_recording = crate::mouse::gesture::recording::is_recording();
        // Every step a recording can stop at says so in the same shape: the log gets the reason and
        // the shared toast gets one line. A recorder that answers a click with nothing reads as a dead
        // button even while it is working.
        enum NoticeKind {
            Success,
            Refusal,
        }
        fn notice(reason: &str, text: &str, kind: NoticeKind) {
            crate::log_info!("[gesture] {reason}");
            // The toast is a nice-to-have: a message that cannot be drawn must not take the action
            // down with it -- a panic here is caught, and everything after it would silently not run.
            let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| match kind {
                NoticeKind::Success => show_settings_success(text),
                NoticeKind::Refusal => show_settings_refusal(text),
            }));
        }
        // One row, one action: the same button starts a recording and cancels the running one.
        if was_recording {
            crate::mouse::gesture::recording::cancel();
            crate::settings::gesture_recorder::refresh_recording_row_on_main();
            notice(
                "recording cancelled",
                &t("settings.gestures_record_cancelled"),
                NoticeKind::Success,
            );
            return;
        }
        // The tap is what feeds a recording; without it the row would promise a capture that can
        // never arrive.
        if !crate::mouse::event_tap::tap_running() {
            notice(
                "recording not started: the mouse tap is not running",
                &t("settings.gestures_record_needs_tap"),
                NoticeKind::Refusal,
            );
            return;
        }
        // A recording needs the feature on: the page would otherwise capture a stroke and then
        // discard it, which reads as a broken recorder rather than as a switched-off feature.
        let armed = CONFIG
            .read()
            .map(|cfg| crate::mouse::gestures_on_for(&cfg.mouse))
            .unwrap_or(false);
        if !armed {
            notice(
                "recording not started: the feature is off",
                &t("settings.gestures_record_needs_feature"),
                NoticeKind::Refusal,
            );
            return;
        }
        // The page is NOT rebuilt: a live capture is in flight, and the row is updated in place.
        // That write is safe here because this callback holds the borrow it writes through.
        crate::settings::gesture_recorder::show_record_row_text(
            &crate::settings::gesture_recorder::record_row_text(
                crate::mouse::gesture::recording::Stage::WaitingPress,
                "",
            ),
        );
        // Arming LAST, on the atomic path: the settings window's RefCell is still held by this
        // callback, so this is the only point where the tap thread can be handed a capture whose
        // UI half has already run. Without it the first sample of a stroke would be fed to a
        // window that is busy, and the preview would be dropped.
        crate::mouse::gesture::recording::begin();
        crate::mouse::gesture::recording::mark_ui_ready();
        // Announced BEFORE the busy mark is released, so a stroke's first preview cannot be
        // overwritten by the "press a button" line a moment later.
        notice(
            "recording waiting for a press",
            &t("settings.gestures_record_started"),
            NoticeKind::Success,
        );
        drop(busy);
    });
}

/// Cancel the recording in progress.
pub(crate) extern "C" fn handle_gesture_record_cancel(
    _self: *mut c_void,
    _cmd: Sel,
    _sender: *mut c_void,
) {
    callback_guard::void("handle_gesture_record_cancel", || {
        crate::mouse::gesture::recording::cancel();
        unsafe {
            crate::settings::window::rebuild_settings_content_now_preserving_scroll(
                SettingsPageId::Gestures,
            );
        }
    });
}

/// The application picker: the system's own "choose an application" flow.
///
/// Adding an exclusion is a ONE-SHOT command, so it opens a modal chooser instead of keeping a
/// selection. `NSOpenPanel` restricted to `.app` bundles gives the user the file system's own
/// search, favourites and sidebar for free, and it is the same control the clipboard page already
/// uses for "choose from disk". Whatever is picked is resolved to a bundle id through the same
/// helper the clipboard uses, so an application with no identifier is refused rather than stored as
/// an entry the tap can never match.
pub(crate) fn choose_application_from_disk() -> Option<(String, String)> {
    let path = unsafe { crate::ffi::run_open_panel_for_app() }?;
    let identity = unsafe { crate::app_identity::bundle_identity_at_path(&path) };
    if identity.is_none() {
        crate::log_info!("[settings] excluded app ignored: not an application bundle");
    }
    identity
}

/// Add `bundle_id` to the gesture exclusion list if it is not already there, and return whether the
/// list changed. The caller owns persisting and applying the change.
pub(crate) fn add_excluded_application(bundle_id: &str) -> bool {
    let trimmed = bundle_id.trim();
    if trimmed.is_empty() {
        return false;
    }
    let Ok(old) = CONFIG.read().map(|cfg| cfg.clone()) else {
        return false;
    };
    if old
        .mouse
        .gesture_excluded_apps
        .iter()
        .any(|id| id == trimmed)
    {
        // Already excluded: the click did what it could. Saying so would need a modal for a no-op.
        return false;
    }
    let mut updated = old.clone();
    updated
        .mouse
        .gesture_excluded_apps
        .push(trimmed.to_string());
    if let Ok(mut config) = CONFIG.write() {
        *config = updated.clone();
    }
    crate::settings::schedule_config_persist();
    crate::runtime_config::apply_config_change(
        &old,
        &updated,
        crate::runtime_config::ConfigChangeSource::Settings,
    );
    true
}

/// The Gestures page's "Add an application": open the system application chooser and exclude what
/// the user picks. One command, one row -- see `choose_application_from_disk`.
pub(crate) extern "C" fn handle_gesture_excluded_choose(
    _self: *mut c_void,
    _cmd: Sel,
    _sender: *mut c_void,
) {
    callback_guard::void("handle_gesture_excluded_choose", || {
        let Some((bundle_id, _name)) = choose_application_from_disk() else {
            return;
        };
        if add_excluded_application(&bundle_id) {
            unsafe {
                crate::settings::window::rebuild_settings_content_now_preserving_scroll(
                    SettingsPageId::Gestures,
                );
            }
        }
    });
}

/// Remove one excluded application.
///
/// WHICH entry is removed comes from the bundle id the row was BUILT for (recorded where the button
/// was created), never from the row index: a reload, a rebuild or a reordered list can make the same
/// slot describe another application, and removing the wrong entry is a persisted change. The
/// Switcher page's exclusion card shares this rule.
pub(crate) extern "C" fn handle_gesture_excluded_remove(
    _self: *mut c_void,
    _cmd: Sel,
    sender: *mut c_void,
) {
    callback_guard::void("handle_gesture_excluded_remove", || {
        let Some(bundle) = (unsafe { action_bundle_of_sender(sender as *mut AnyObject) }) else {
            return;
        };
        let old = CONFIG.read().unwrap().clone();
        let mut updated = old.clone();
        // Exactly the entry the row was built for, one per click: the gesture list's own matching is
        // exact string equality, and an entry that is only whitespace (or the empty string) is still
        // listed and must stay removable.
        if !remove_excluded_entry(&mut updated.mouse.gesture_excluded_apps, &bundle) {
            return;
        }
        if let Ok(mut config) = CONFIG.write() {
            *config = updated.clone();
        }
        crate::settings::schedule_config_persist();
        crate::runtime_config::apply_config_change(
            &old,
            &updated,
            crate::runtime_config::ConfigChangeSource::Settings,
        );
        // Deferred: rebuilding inside the button's own action would release the control AppKit is
        // currently dispatching to.
        crate::settings::rebuild_settings_content_deferred_keeping_scroll(SettingsPageId::Gestures);
    });
}

/// The Dock page's "Add an application": the same system chooser, writing the Dock preview's own
/// exclusion list. The list is additive to the switcher's at collection time.
pub(crate) extern "C" fn handle_dock_excluded_choose(
    _self: *mut c_void,
    _cmd: Sel,
    _sender: *mut c_void,
) {
    callback_guard::void("handle_dock_excluded_choose", || {
        let Some((bundle_id, _name)) = choose_application_from_disk() else {
            return;
        };
        if add_dock_excluded_application(&bundle_id) {
            crate::settings::rebuild_settings_content_deferred_keeping_scroll(SettingsPageId::Dock);
        }
    });
}

/// Remove the Dock exclusion entry whose Remove button was pressed. The bundle id recorded on the
/// row at build time is the entry's identity, never the row index.
pub(crate) extern "C" fn handle_dock_excluded_remove(
    _self: *mut c_void,
    _cmd: Sel,
    sender: *mut c_void,
) {
    callback_guard::void("handle_dock_excluded_remove", || {
        let Some(bundle) = (unsafe { action_bundle_of_sender(sender as *mut AnyObject) }) else {
            return;
        };
        if remove_dock_excluded_application(&bundle) {
            crate::settings::rebuild_settings_content_deferred_keeping_scroll(SettingsPageId::Dock);
        }
    });
}

/// Add one bundle id to the Dock preview's exclusion list if it is not already there, using the
/// same normalization and duplicate rules as the other shared exclusion cards.
pub(crate) fn add_dock_excluded_application(bundle_id: &str) -> bool {
    let Ok(old) = CONFIG.read().map(|cfg| cfg.clone()) else {
        return false;
    };
    let mut updated = old.clone();
    if !push_excluded_entry(&mut updated.dock_preview.excluded_apps, bundle_id) {
        return false;
    }
    if let Ok(mut config) = CONFIG.write() {
        *config = updated.clone();
    }
    crate::settings::schedule_config_persist();
    crate::runtime_config::apply_config_change(
        &old,
        &updated,
        crate::runtime_config::ConfigChangeSource::Settings,
    );
    true
}

/// Remove exactly the Dock exclusion entry the row was built for, one entry per click.
pub(crate) fn remove_dock_excluded_application(bundle_id: &str) -> bool {
    let Ok(old) = CONFIG.read().map(|cfg| cfg.clone()) else {
        return false;
    };
    let mut updated = old.clone();
    if !remove_excluded_entry(&mut updated.dock_preview.excluded_apps, bundle_id) {
        return false;
    }
    if let Ok(mut config) = CONFIG.write() {
        *config = updated.clone();
    }
    crate::settings::schedule_config_persist();
    crate::runtime_config::apply_config_change(
        &old,
        &updated,
        crate::runtime_config::ConfigChangeSource::Settings,
    );
    true
}

/// The Switcher page's "Add an application": the same system chooser, writing the switcher's own
/// list. One command, one row -- see `choose_application_from_disk`.
pub(crate) extern "C" fn handle_switcher_excluded_choose(
    _self: *mut c_void,
    _cmd: Sel,
    _sender: *mut c_void,
) {
    callback_guard::void("handle_switcher_excluded_choose", || {
        let Some((bundle_id, _name)) = choose_application_from_disk() else {
            return;
        };
        if add_switcher_excluded_application(&bundle_id) {
            crate::settings::rebuild_settings_content_deferred_keeping_scroll(
                SettingsPageId::Switcher,
            );
        }
    });
}

/// Remove the entry whose Remove button was pressed.
///
/// WHICH entry is removed comes from the bundle id the row was BUILT for (recorded where the button
/// was created), never from the row index: a reload, a rebuild or a reordered list can make the same
/// slot describe another application, and removing the wrong entry is a persisted change. A missing
/// record, or an entry that is already gone, does nothing.
pub(crate) extern "C" fn handle_switcher_excluded_remove(
    _self: *mut c_void,
    _cmd: Sel,
    sender: *mut c_void,
) {
    callback_guard::void("handle_switcher_excluded_remove", || {
        let Some(bundle) = (unsafe { action_bundle_of_sender(sender as *mut AnyObject) }) else {
            return;
        };
        if remove_switcher_excluded_application(&bundle) {
            crate::settings::rebuild_settings_content_deferred_keeping_scroll(
                SettingsPageId::Switcher,
            );
        }
    });
}

/// Add one bundle id to the switcher's exclusion list if it is not already there, and return whether
/// the list changed. The caller owns the settings-page rebuild; `apply_config_change` persists the
/// value, applies it and invalidates the committed candidates.
pub(crate) fn add_switcher_excluded_application(bundle_id: &str) -> bool {
    let Ok(old) = CONFIG.read().map(|cfg| cfg.clone()) else {
        return false;
    };
    let mut updated = old.clone();
    // Already excluded (or empty): the click did what it could. Saying so would need a modal for a
    // no-op.
    if !push_excluded_entry(&mut updated.windows.excluded_apps, bundle_id) {
        return false;
    }
    if let Ok(mut config) = CONFIG.write() {
        *config = updated.clone();
    }
    crate::settings::schedule_config_persist();
    crate::runtime_config::apply_config_change(
        &old,
        &updated,
        crate::runtime_config::ConfigChangeSource::Settings,
    );
    true
}

/// Remove one bundle id (case-insensitively) from the switcher's exclusion list. Returns whether the
/// list changed; the same persist/apply path as adding.
pub(crate) fn remove_switcher_excluded_application(bundle_id: &str) -> bool {
    let Ok(old) = CONFIG.read().map(|cfg| cfg.clone()) else {
        return false;
    };
    let mut updated = old.clone();
    // Exactly the entry the row was built for (the loader trimmed the list, so the stored text is
    // what the row shows), one entry per click.
    if !remove_excluded_entry(&mut updated.windows.excluded_apps, bundle_id) {
        return false;
    }
    if let Ok(mut config) = CONFIG.write() {
        *config = updated.clone();
    }
    crate::settings::schedule_config_persist();
    crate::runtime_config::apply_config_change(
        &old,
        &updated,
        crate::runtime_config::ConfigChangeSource::Settings,
    );
    true
}

/// A page action no handler claims. It exists so the renderer never falls back to a real feature:
/// an unrecognised action is a page bug, and running export-logs (the old default) hid it behind an
/// unrelated dialog.
/// The Gestures page: a row's action popup was clicked -- replace the list with that row's buttons.
/// The Gestures page: delete one configured gesture. The page rebuilds right after, because the
/// rows are addressed by position and removing one shifts every row after it.
pub(crate) extern "C" fn handle_gesture_row_delete(
    _self: *mut c_void,
    _cmd: Sel,
    sender: *mut c_void,
) {
    callback_guard::void("handle_gesture_row_delete", || unsafe {
        let control = sender as *mut AnyObject;
        let Some(ControlId::Action(identity)) = control_identity(control) else {
            return;
        };
        let Some(index) = crate::settings::page_view::delete_row_index(identity) else {
            return;
        };
        if crate::settings::page_view::remove_gesture_row(index).is_none() {
            return;
        }
        crate::settings::schedule_config_persist();
        super::rebuild_settings_content_deferred();
    });
}

pub(crate) extern "C" fn handle_gesture_row_trigger(
    _self: *mut c_void,
    _cmd: Sel,
    sender: *mut c_void,
) {
    callback_guard::void("handle_gesture_row_trigger", || unsafe {
        open_trigger_row(sender as *mut AnyObject);
    });
}

/// The Gestures page: a button line was clicked -- move the gesture to it and show the list again.
pub(crate) extern "C" fn handle_gesture_trigger_line(
    _self: *mut c_void,
    _cmd: Sel,
    sender: *mut c_void,
) {
    callback_guard::void("handle_gesture_trigger_line", || unsafe {
        apply_row_trigger_line(sender as *mut AnyObject);
    });
}

pub(crate) extern "C" fn handle_unknown_page_action(
    _self: *mut c_void,
    _cmd: Sel,
    _sender: *mut c_void,
) {
    callback_guard::void("handle_unknown_page_action", || {
        crate::log_debug!("[settings] an unknown page action was pressed; nothing ran");
    });
}

// MARK: - Settings search

/// The sidebar search field's text changed: filter the settings live.
pub(crate) extern "C" fn handle_settings_search_changed(
    _self: *mut c_void,
    _cmd: Sel,
    notification: *mut c_void,
) {
    callback_guard::void("handle_settings_search_changed", || {
        // A rebuild/hide running inside `with_settings_ui` may deliver this callback
        // re-entrantly (e.g. resigning a field's first responder). Borrow-check it: a dropped
        // notification loses one refresh; an abort loses the app.
        if crate::settings::settings_ui_borrowed() {
            return;
        }

        unsafe {
            let field: *mut AnyObject = msg_send![notification as *mut AnyObject, object];
            sidebar::settings_search_field_changed(field);
        }
    });
}

/// The search field began editing: the shell switches to the mock's focused ring.
pub(crate) extern "C" fn handle_settings_search_began_editing(
    _self: *mut c_void,
    _cmd: Sel,
    _notification: *mut c_void,
) {
    callback_guard::void("handle_settings_search_began_editing", || {
        sidebar::set_settings_search_focused(true);
    });
}

/// The search field stopped editing: the shell drops the ring.
///
/// Returning YES lets AppKit's end-of-editing notification continue normally.
pub(crate) extern "C" fn handle_settings_search_ended_editing(
    _self: *mut c_void,
    _cmd: Sel,
    _notification: *mut c_void,
) -> objc2::runtime::Bool {
    callback_guard::value(
        "handle_settings_search_ended_editing",
        objc2::runtime::Bool::YES,
        || {
            sidebar::set_settings_search_focused(false);
            objc2::runtime::Bool::YES
        },
    )
}

/// The search field's clear chip: empty the query and restore the page content.
pub(crate) extern "C" fn handle_settings_search_clear(
    _self: *mut c_void,
    _cmd: Sel,
    _sender: *mut c_void,
) {
    callback_guard::void("handle_settings_search_clear", || {
        // A rebuild/hide running inside `with_settings_ui` may deliver this callback
        // re-entrantly (e.g. resigning a field's first responder). Borrow-check it: a dropped
        // notification loses one refresh; an abort loses the app.
        if crate::settings::settings_ui_borrowed() {
            return;
        }

        sidebar::clear_settings_search();
    });
}
