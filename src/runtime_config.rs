//! Central runtime application for configuration changes.

use crate::config::Config;

/// Configuration change source, distinguishing initial startup from runtime deltas.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ConfigChangeSource {
    Startup,
    Settings,
    Reload,
    RestoreDefaults,
    Menu,
}

#[derive(Debug, Default, PartialEq, Eq)]
struct ChangeFlags {
    visual: bool,
    settings_appearance: bool,
    panel_material: bool,
    glass_tint: bool,
    locale: bool,
    modifier: bool,
    startup: bool,
    logging: bool,
    windows_disabled: bool,
    thumbnails: bool,
    focused_thumbnail_prewarm: bool,
    /// The Dock preview's hover peek. It shares the Dock page's switch group, so a reload that only
    /// flips it has to reach that page's controls like `dock_preview` does.
    dock_peek: bool,
    dock_hide_click: bool,
    /// The Dock preview's list-only presentation: it decides the panel's mode, so a flip reshapes
    /// the panel exactly the way a threshold change does.
    dock_list_mode: bool,
    show_app_name_in_cards: bool,
    // The footer title's visibility changed. That switch also decides whether the footer band exists,
    // and the band is summon-time geometry (card viewport, document, scroller, panel height), so a
    // standing panel is dismissed rather than repainted; an open settings window follows in place
    // like any other reloaded control.
    show_footer_title: bool,
    // The footer title's *size* changed without crossing 0: the band height follows the text size, so
    // the geometry has to be re-laid out and an open settings page has to update the slider + readout.
    status_bar_size: bool,
    // The pinned card size changed: the overlay picks it up on its next layout, and an open settings
    // window has to follow in place (`refresh_switcher_keystroke_and_mouse_controls_from_config`).
    thumbnail_size: bool,
    // The candidate scope itself changed: the cards already built no longer describe what the
    // switch now admits, so an open overlay must be dismissed rather than reused.
    show_other_desktops: bool,
    // The switcher's exclusion list changed. Same consequence as `show_other_desktops` -- the
    // committed candidates no longer describe the policy -- plus the settings page's list card has
    // to be rebuilt when the change came from outside the page. NOT set on startup: the collection
    // reads the configuration directly, and a startup flag would queue a pointless invalidation.
    switcher_excluded_apps: bool,
    mouse: bool,
    /// The gesture master switch moved. It lives in the mouse section but has its own page, so it
    /// is compared separately from everything else on the Mouse page.
    gestures: bool,
    clipboard_enabled: bool,
    clipboard_shortcut: bool,
    /// The persisted pause intent changed (menu, settings switch, or an edited config file).
    clipboard_paused: bool,
    /// The excluded-applications list changed (the settings list, or an edited config file).
    clipboard_excluded_apps: bool,
    // The "separate clear all" switch: the picker header shows or hides its second button live.
    clipboard_clear_actions: bool,
    clipboard_image_rows: bool,
    // QR visibility changed: stored payloads are reinterpreted live, so an open picker/detail must repaint.
    clipboard_recognize_qr_codes: bool,
    // Where the picker opens on its screen ("cursor" / "center"). A standing panel keeps where it was
    // summoned -- the rule the pointer-relative placement has always followed -- so this only has to
    // reach an open Settings page; the next summon reads it.
    clipboard_picker_placement: bool,
    // The entry limit changed. Lowering it trims the history NOW rather than on the next copy (the
    // settings field's commit is where a destructive limit takes effect), and an open settings page
    // has to show the committed number. Deliberately not tied to `startup`: the load path trims the
    // merged history on its own, and this branch would only ever run against an empty one.
    clipboard_max_entries: bool,
    // The binding list or either group switch changed: the engine republishes its table and starts
    // or stops the tap. The two legacy switches (which used to own a tap each) are covered by this
    // one flag: one engine now serves both groups.
    key_bindings: bool,
    keystroke_display: bool,
    updates: bool,
    // Any of the four in-panel action switches changed: the panel's published key snapshot has to
    // be rebuilt, or the tap keeps claiming (or ignoring) the old chord set.
    panel_actions: bool,
    // The menu-bar icon visibility changed. Separate from `startup`, which syncs the login item:
    // toggling the icon must not re-register the app with the system, and a login-item change must
    // not restyle the status item.
    menu_bar_icon: bool,
    // The Dock previews switch: start/stop the observer, hide the panel, refresh the settings row.
    dock_preview: bool,
    // The row/list threshold: an open panel was laid out with the old one, so it is hidden and the
    // next hover opens with the new threshold. Independent of the on/off switch.
    dock_cards_per_row: bool,
    // The Dock preview's own exclusion list. A standing panel was collected before the refusal,
    // so it is dropped; the next hover collects under the new additive policy.
    dock_excluded_apps: bool,
    // Either quit-on-last-window switch changed. Neither drives runtime state -- the switch is read
    // from the live configuration when a close starts -- so this exists only so an open Settings
    // page follows a reload or a defaults restore instead of showing the replaced value.
    quit_on_last_window_close: bool,
    // Any Finder Menu field changed. The extension renders a model the main app pushes, so it has
    // to be broadcast; an open Settings page has to follow in place like any other section.
    finder_menu: bool,
}

/// Smoke entry: install `new` and run the real apply path, so the runner exercises the same
/// dispatch a settings change does rather than calling the Dock module directly. Returns whether the
/// runtime reported a threshold change.
pub(crate) fn smoke_apply_threshold(old: &Config, new: &Config) -> bool {
    if let Ok(mut config) = crate::config::CONFIG.write() {
        *config = new.clone();
    }
    let flags = change_flags(old, new, ConfigChangeSource::Settings);
    apply_config_change(old, new, ConfigChangeSource::Settings);
    flags.dock_cards_per_row
}

/// Test entry: does this config change make an already-open settings window re-read its
/// controls in place? Both halves are the runtime path's own functions, so a field that drives
/// the trigger and the descriptions that write the controls can be asserted together.
#[cfg(test)]
pub(crate) fn change_needs_in_place_control_sync(old: &Config, new: &Config) -> bool {
    needs_in_place_control_sync(&change_flags(old, new, ConfigChangeSource::Settings))
}

/// Whether an already-open settings window has to re-read the config in place after this change.
///
/// Pure so the trigger can be asserted without a window: adding a field to `ChangeFlags` without
/// adding it here leaves the page showing the old value while the app uses the new one (the
/// thumbnail size hit exactly that).
fn needs_in_place_control_sync(flags: &ChangeFlags) -> bool {
    flags.modifier
        || flags.panel_actions
        || flags.thumbnails
        || flags.focused_thumbnail_prewarm
        || flags.thumbnail_size
        // The card switches live on the Switcher page and are re-read in place below. Without
        // this a reload that only flips one of them updates the cards and leaves the switch showing
        // the old value.
        || flags.show_app_name_in_cards
        || flags.show_footer_title
        || flags.status_bar_size
        || flags.clipboard_image_rows
        || flags.clipboard_recognize_qr_codes
        || flags.clipboard_paused
        || flags.clipboard_picker_placement
        || flags.keystroke_display
        || flags.mouse
        // The Gestures page draws the trail and hint switches, and the HUD reads the values they
        // edit: a reload that only flips one of them must reach the switches, or the page shows a
        // state the next stroke will not obey.
        || flags.gestures
        || flags.key_bindings
        || flags.finder_menu
        // The About page's two update switches are described rows; a reload, import or defaults
        // restore that moves them leaves the page showing the old state without this.
        || flags.updates
        || flags.glass_tint
        || flags.quit_on_last_window_close
        || flags.dock_preview
        || flags.dock_cards_per_row
        || flags.dock_peek
        || flags.dock_hide_click
        || flags.dock_list_mode
}

/// The pages the in-place refresh writes when the settings window is open.
///
/// A hand-written list is the kind that drifts: a migrated page left out of it keeps showing the
/// values a reload replaced while the runtime already uses the new ones. It lives here so the list
/// is assertable without a window, and every caller reads this one.
pub(crate) const IN_PLACE_REFRESH_PAGES: [crate::settings::SettingsPageId; 9] = [
    crate::settings::SettingsPageId::Switcher,
    crate::settings::SettingsPageId::General,
    crate::settings::SettingsPageId::Dock,
    crate::settings::SettingsPageId::Clipboard,
    crate::settings::SettingsPageId::About,
    crate::settings::SettingsPageId::KeystrokeDisplay,
    crate::settings::SettingsPageId::FinderMenu,
    crate::settings::SettingsPageId::Gestures,
    crate::settings::SettingsPageId::KeyBindings,
];

/// Appearance fields that, when they change, require rebuilding the settings content: the window's
/// own layers are painted from concrete palette colors at construction time. `panel_material` is
/// deliberately excluded -- the settings palette follows the theme, and the material's only
/// structural effect on the page (the glass-style row) is reflowed in place.
fn appearance_excluding_material_changed(old: &Config, new: &Config) -> bool {
    old.appearance.theme != new.appearance.theme
        || old.appearance.glass_style != new.appearance.glass_style
        || old.appearance.corner_radius != new.appearance.corner_radius
        || old.colors != new.colors
}

/// Whether a change requires rebuilding the settings content in place.
///
/// Shared by the runtime apply path and the import replay so the two cannot disagree about whether
/// `apply_config_change` rebuilt the window. Fonts and layout stay out on purpose: a slider drag
/// must not rebuild.
pub(crate) fn settings_window_rebuild_required(old: &Config, new: &Config) -> bool {
    appearance_excluding_material_changed(old, new) || old.i18n.locale != new.i18n.locale
}

fn change_flags(old: &Config, new: &Config, source: ConfigChangeSource) -> ChangeFlags {
    let startup = matches!(source, ConfigChangeSource::Startup);
    ChangeFlags {
        visual: old.appearance != new.appearance
            || old.layout.card_text_size != new.layout.card_text_size
            || old.layout.thumbnail_size != new.layout.thumbnail_size
            || old.colors != new.colors
            || old.fonts != new.fonts,
        settings_appearance: appearance_excluding_material_changed(old, new),
        panel_material: old.appearance.panel_material != new.appearance.panel_material,
        glass_tint: old.appearance.glass_tint_enabled != new.appearance.glass_tint_enabled,
        locale: old.i18n.locale != new.i18n.locale,
        modifier: startup || old.keyboard.modifier != new.keyboard.modifier,
        startup: startup || old.startup.launch_at_login != new.startup.launch_at_login,
        menu_bar_icon: startup || old.startup.hide_menu_bar_icon != new.startup.hide_menu_bar_icon,
        dock_preview: old.dock_preview.enabled != new.dock_preview.enabled,
        dock_cards_per_row: old.dock_preview.cards_per_row != new.dock_preview.cards_per_row,
        dock_peek: old.dock_preview.peek_on_hover != new.dock_preview.peek_on_hover,
        dock_hide_click: old.dock_preview.frontmost_icon_click_action
            != new.dock_preview.frontmost_icon_click_action
            || old.dock_preview.restore_minimized_on_icon_click
                != new.dock_preview.restore_minimized_on_icon_click
            || old.dock_preview.cmd_right_click_quit != new.dock_preview.cmd_right_click_quit,
        dock_list_mode: old.dock_preview.list_mode != new.dock_preview.list_mode,
        dock_excluded_apps: old.dock_preview.excluded_apps != new.dock_preview.excluded_apps,
        logging: startup || old.logging.level != new.logging.level,
        windows_disabled: !new.windows.enabled
            && (startup || old.windows.enabled != new.windows.enabled),
        thumbnails: startup || old.layout.thumbnails_enabled != new.layout.thumbnails_enabled,
        focused_thumbnail_prewarm: startup
            || old.layout.focused_thumbnail_prewarm != new.layout.focused_thumbnail_prewarm,
        show_app_name_in_cards: old.layout.show_app_name_in_cards
            != new.layout.show_app_name_in_cards,
        // The footer band is driven by the size now (0 = no band), so this flag tracks the derived
        // visibility: comparing the retired `layout.show_footer_title` bool would leave a standing
        // panel with its old geometry after the size crosses 0.
        show_footer_title: (old.fonts.status_bar_size > 0.0) != (new.fonts.status_bar_size > 0.0),
        status_bar_size: old.fonts.status_bar_size != new.fonts.status_bar_size,
        thumbnail_size: old.layout.thumbnail_size != new.layout.thumbnail_size,
        show_other_desktops: old.windows.show_other_desktops != new.windows.show_other_desktops,
        switcher_excluded_apps: old.windows.excluded_apps != new.windows.excluded_apps,
        mouse: startup || old.mouse != new.mouse,
        // The page's own fields, traced one by one. The `mouse` flag above is set on every launch
        // (it is `startup || ...`), so leaning on it would hide a reload that only turned one
        // presentation switch off behind a flag that was already set.
        gestures: old.mouse.gestures_enabled != new.mouse.gestures_enabled
            || old.mouse.gestures != new.mouse.gestures
            // The trigger moves every row to another button, so a change to it alone is a change of
            // what the tap claims.
            || old.mouse.gesture_button != new.mouse.gesture_button
            || old.mouse.gesture_devices != new.mouse.gesture_devices
            || old.mouse.gesture_show_trail != new.mouse.gesture_show_trail
            || old.mouse.gesture_show_hint != new.mouse.gesture_show_hint
            || old.mouse.gesture_excluded_apps != new.mouse.gesture_excluded_apps,
        clipboard_enabled: startup || old.clipboard.enabled != new.clipboard.enabled,
        clipboard_shortcut: startup || old.clipboard.shortcut != new.clipboard.shortcut,
        clipboard_paused: startup || old.clipboard.paused != new.clipboard.paused,
        clipboard_excluded_apps: startup
            || old.clipboard.excluded_apps != new.clipboard.excluded_apps,
        clipboard_clear_actions: startup
            || old.clipboard.separate_clear_all != new.clipboard.separate_clear_all,
        clipboard_image_rows: startup || old.clipboard.image_rows != new.clipboard.image_rows,
        clipboard_recognize_qr_codes: old.clipboard.recognize_qr_codes
            != new.clipboard.recognize_qr_codes,
        clipboard_picker_placement: startup
            || old.clipboard.picker_placement != new.clipboard.picker_placement,
        clipboard_max_entries: old.clipboard.max_entries != new.clipboard.max_entries,
        key_bindings: startup || old.key_bindings != new.key_bindings,
        keystroke_display: startup || old.keystroke_display != new.keystroke_display,
        updates: startup
            || old.updates.automatically_check != new.updates.automatically_check
            || old.updates.automatically_download != new.updates.automatically_download,
        panel_actions: startup
            || old.windows.panel_close_enabled != new.windows.panel_close_enabled
            || old.windows.panel_minimize_enabled != new.windows.panel_minimize_enabled
            || old.windows.panel_hide_enabled != new.windows.panel_hide_enabled
            || old.windows.panel_quit_enabled != new.windows.panel_quit_enabled,
        // Not tied to `startup`: the main app's startup path already owns the first broadcast, and
        // the comparison is what makes an edit, a reload and a defaults restore reach the extension.
        quit_on_last_window_close: old.windows.quit_on_last_window_close
            != new.windows.quit_on_last_window_close
            || old.dock_preview.quit_on_last_window_close
                != new.dock_preview.quit_on_last_window_close,
        finder_menu: old.finder_menu != new.finder_menu,
    }
}

/// Whether a modifier change must be refused because configured gestures already use the chord.
///
/// Only a change the USER made is refused (the settings popup or the menu): a file, an import or a
/// restore states a whole configuration at once and is honoured as written -- silently contradicting
/// it would leave the runtime disagreeing with the disk. A change that keeps the value, or one that
/// moves the switcher OFF a conflicting chord, is always allowed.
fn modifier_change_is_refused(
    source: ConfigChangeSource,
    old: &Config,
    requested: &Config,
) -> bool {
    if !matches!(
        source,
        ConfigChangeSource::Settings | ConfigChangeSource::Menu
    ) {
        return false;
    }
    if old.keyboard.modifier == requested.keyboard.modifier {
        return false;
    }
    crate::settings::rows_shadowed_by_switcher(requested) > 0
}

/// Put the stored modifier back and say why the change was refused.
///
/// The control and the menu keep the old value, so the page never shows a mode the switcher is not
/// in; the runtime mode is untouched because it was never changed.
fn refuse_modifier_change(old: &Config, requested: &Config) {
    let keep = old.keyboard.modifier.clone();
    if let Ok(mut cfg) = crate::config::CONFIG.write() {
        cfg.keyboard.modifier = keep;
    }
    // The menu path persisted the requested value before it applied the change; this writes the
    // restored one, and the settings path is covered by the same call.
    crate::config::persist_config_now();
    crate::settings::refresh_switcher_keystroke_and_mouse_controls_from_config();
    if let Some(text) = crate::settings::switcher_modifier_conflict_message(requested) {
        crate::ui::toast::show_refused(&text);
    }
}

/// Whether the swapper's modifier change makes the built Gestures page describe the old value.
///
/// The page's action popup filters the Tab chords the switcher owns, and a gesture row says when
/// its own chord is shadowed -- both are decided from `keyboard.modifier` while the page is built.
/// The in-place refresh only writes `ControlId::Field` controls, so a gesture row's popup and label
/// keep the previous value until the page is rebuilt.
fn gestures_page_needs_rebuild(flags: &ChangeFlags) -> bool {
    flags.modifier
}

/// Whether this change can create or dissolve a reserved-chord collision: the switcher's modifier,
/// the clipboard shortcut and the binding list are the three inputs the coordination reads.
///
/// Pure, so the wiring is assertable without running the side effects (the same shape as
/// `needs_in_place_control_sync`).
fn needs_reserved_shortcut_coordination(flags: &ChangeFlags) -> bool {
    flags.modifier || flags.clipboard_shortcut || flags.key_bindings
}

/// Apply all runtime side effects for a new configuration in one pass.
/// What the reload path should do with the clipboard gate, from the two configs.
///
/// Pure so the ordering can be asserted without the AppKit main thread: `paused` outranks the master
/// switch, so neither disabling nor re-enabling a paused session may open the gate -- only a genuine
/// pause->resume transition may try, and even that can fail to baseline.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum PauseGateAction {
    /// Leave the gate exactly as it is.
    Leave,
    /// The session became paused: close the gate.
    Pause,
    /// The session was paused and is now not: try to resume (which re-baselines).
    Resume,
}

pub(crate) fn pause_gate_action(old_paused: bool, new_paused: bool) -> PauseGateAction {
    if new_paused {
        PauseGateAction::Pause
    } else if old_paused {
        PauseGateAction::Resume
    } else {
        PauseGateAction::Leave
    }
}

/// Whether a change to an exclusion list has to rebuild the settings content. Used by both lists
/// (the clipboard's and the switcher's), because both cards are laid out from their list.
///
/// The settings UI's own edits queue that rebuild themselves, and startup is not a list change:
/// `change_flags` marks the clipboard field true for every startup, so queueing there would leave a
/// rebuild request behind that runs on a later run-loop turn -- possibly while someone is
/// interacting with the page it replaces. A change from an edited config file, a restore, or the
/// menu still is a list change and rebuilds.
fn rebuilds_settings_for_list_change(list_changed: bool, source: ConfigChangeSource) -> bool {
    list_changed
        && !matches!(
            source,
            ConfigChangeSource::Settings | ConfigChangeSource::Startup
        )
}

pub(crate) fn apply_config_change(old: &Config, new: &Config, source: ConfigChangeSource) {
    let started = std::time::Instant::now();
    let flags = change_flags(old, new, source);

    // Reserved chords are settled once, before anything below publishes a table, caches the
    // clipboard chord or paints a control: a modifier change, a clipboard change and a binding edit
    // can each create a collision, and every consumer has to see the same settled config. The
    // settled copy is what the branches below read, so no later `publish` can disagree with it.
    let effective = if needs_reserved_shortcut_coordination(&flags) {
        let mut candidate = match crate::config::CONFIG.read() {
            Ok(cfg) => cfg.clone(),
            Err(_) => new.clone(),
        };
        let conflicts = candidate.settle_reserved_shortcuts();
        if conflicts.is_empty() {
            candidate
        } else {
            for conflict in &conflicts {
                crate::log_info!("[keybind] {} (reserved shortcut coordination)", conflict);
            }
            if let Ok(mut current) = crate::config::CONFIG.write() {
                *current = candidate.clone();
            }
            crate::config::persist_config_now();
            candidate
        }
    } else {
        match crate::config::CONFIG.read() {
            Ok(cfg) => cfg.clone(),
            Err(_) => new.clone(),
        }
    };

    // A clipboard purge an earlier session could not finish runs first, on every apply and whether
    // the clipboard switch is on or off (`clear_on_quit` failures happen with it on). It must come
    // before anything loads or writes, or the user sees records they asked to delete. Cheap when
    // nothing is pending: two existence checks.
    if old.clipboard.recognize_qr_codes && !new.clipboard.recognize_qr_codes {
        crate::clipboard::note_barcode_recognition_disabled();
    }

    let purge = crate::clipboard::process_pending_purge();
    if purge == crate::clipboard::PurgeProgress::Completed
        && new.clipboard.enabled
        && crate::clipboard::needs_load()
    {
        // The purge left the session uninitialized (its key is acquired by a load, off the main
        // thread). Without this, a session that recovered from a purge failure would stay unable to
        // save until the next launch. `reload_storage`, not `start`: the polling timer is usually
        // already running, and `start` would return before loading.
        crate::clipboard::reload_storage();
    }

    if flags.locale {
        crate::i18n::apply_config_locale(&new.i18n.locale);
    }

    if flags.glass_tint {
        // The keystroke panel's passive/active glass appearance is baked into AppKit's rendering
        // state once the window is ordered in. Unlike the ordinary tint and veil properties, that
        // part does not repaint in place, so the next key render recreates the cached window.
        unsafe {
            crate::keystroke_display::drop_cached_panel();
        }
    }

    if flags.clipboard_recognize_qr_codes {
        // QR visibility can change which entries match the active search. It must be the first
        // clipboard rebuild in a combined reload: a later row-height/theme rebuild may re-layout,
        // but it no longer changes the match set that the identity-preserving pass corrected.
        crate::clipboard::refresh_barcode_visibility_after_config_change();
    }

    if flags.visual || flags.locale {
        // UI refresh must run on the main thread; every caller (settings, menu, reload, startup)
        // enters from the main thread.
        crate::ui_coordinator::apply_theme_and_locale_refresh();
    }

    if flags.settings_appearance || flags.locale {
        // Font-size changes only affect the switcher preview; rebuilding Settings makes other
        // controls jump while a slider is being dragged.
        crate::settings::refresh_system_appearance();
    }

    if flags.panel_material {
        // Each material installs a different root view, so existing panels swap their backdrop.
        unsafe {
            crate::overlay::apply_backdrop_material();
            crate::clipboard::apply_backdrop_material();
            crate::keystroke_display::apply_backdrop_material();
        }
        // The settings content is not rebuilt for a material-only change: re-read the material and
        // glass-style controls and reflow the dependent row in place.
        crate::settings::refresh_appearance_controls_from_config();
    }

    if flags.modifier {
        if modifier_change_is_refused(source, old, &effective) {
            // A chord a configured gesture already uses cannot be taken by the switcher either:
            // the two choices are symmetric, and the user's decision was that the SECOND one loses.
            // The stored value goes back, the control and the menu keep the old modifier, and the
            // bubble names what blocked it. Everything else in this change still applies: only the
            // modifier is put back.
            refuse_modifier_change(old, &effective);
        } else {
            crate::menu::set_shortcut_mode(&effective.keyboard.modifier);
            // The reverse direction of the gesture/chord conflict: the switcher just took a chord a
            // configured gesture uses (a file or a reload can still state one). The bubble is the
            // only surface at the point of the change -- the row that explains it lives on another
            // page, possibly in a layer not being edited.
            if !matches!(source, ConfigChangeSource::Startup) {
                crate::settings::announce_gestures_shadowed_by_switcher();
            }
            if gestures_page_needs_rebuild(&flags) {
                // The Gestures page decides which Tab chords its action popup offers, and whether a
                // row's own chord is shadowed, when it is BUILT; the in-place refresh rewrites field
                // controls only, so it never reaches those rows. Without this the page keeps
                // describing the previous modifier -- offering a chord the switcher now eats.
                crate::settings::rebuild_gestures_page_after_switcher_modifier_change();
            }
        }
    }
    if flags.startup {
        crate::autostart::sync(new.startup.launch_at_login);
    }
    if flags.menu_bar_icon {
        crate::menu::set_status_item_visible(!new.startup.hide_menu_bar_icon);
    }
    if flags.dock_preview
        || flags.dock_cards_per_row
        || flags.dock_list_mode
        || flags.dock_excluded_apps
        || flags.switcher_excluded_apps
        || matches!(source, ConfigChangeSource::Startup)
    {
        // Startup seeds the observer's on/off state from the stored switch; a live change starts or
        // stops it. Stopping hides the panel and its tooltip before the observer goes away. A
        // threshold change keeps the observer running but drops the open panel: it was laid out
        // from the old count, and the next hover must open with the new one. The list-mode switch
        // is the same kind of change: it decides the panel's mode, so the standing panel was laid
        // out for a presentation the config no longer wants. An exclusion-list edit also drops it:
        // it may already be showing an application the new policy refuses.
        crate::dock_preview::apply_config_change(new.dock_preview.enabled);
        if (flags.dock_cards_per_row || flags.dock_list_mode) && new.dock_preview.enabled {
            crate::dock_preview::hide_for_layout_change();
        }
        if (flags.dock_excluded_apps || flags.switcher_excluded_apps) && new.dock_preview.enabled {
            // The Dock pass enforces the union of both lists, so either edit invalidates every
            // preview collected under the previous pair. This does not make the Dock-only list a
            // switcher-policy change: `switcher_excluded_apps` remains false for it below.
            crate::dock_preview::hide_for_policy_change();
        }
    }
    if flags.dock_peek {
        // Switching the peek off while it holds a window in front gives the front back first: the
        // switch would otherwise strand an activation whose card the user can no longer see.
        crate::dock_preview::apply_peek_config_change(new.dock_preview.peek_on_hover);
    }
    if flags.dock_hide_click {
        // These click settings choose which kind of Dock tap is installed. Retire every gesture and
        // pending action first, then let the watcher move between passive dismissal and active evidence.
        crate::dock_preview::apply_dock_click_config_change(
            new.dock_preview.enabled,
            &new.dock_preview.frontmost_icon_click_action,
            new.dock_preview.restore_minimized_on_icon_click,
            new.dock_preview.cmd_right_click_quit,
        );
    }
    if flags.logging {
        let level = match new.logging.level.as_str() {
            "debug" => crate::logger::LogLevel::Debug,
            _ => crate::logger::LogLevel::Info,
        };
        crate::logger::reconfigure(level);
    }
    if flags.clipboard_shortcut || flags.modifier || flags.key_bindings {
        // The settled chord, not the requested one: the coordination may have moved it.
        crate::event_monitor::set_clipboard_shortcut(&effective.clipboard.shortcut);
        crate::settings::refresh_clipboard_shortcut_control_from_config();
        // The settled chord: the coordination above may have moved it, and the guide must name
        // the shortcut the app actually listens for.
        crate::onboarding::refresh_clipboard_shortcut(&effective.clipboard.shortcut);
    }
    if flags.clipboard_image_rows {
        crate::clipboard::rebuild_rows_for_layout_change();
    }
    if flags.clipboard_clear_actions {
        crate::clipboard::refresh_clear_actions_after_config_change();
        // An already-open settings window must re-read the switch too, or it shows the old
        // value while the picker header already follows the new one.
        crate::settings::refresh_clipboard_separate_clear_all_switch_from_config();
    }
    if flags.clipboard_max_entries {
        // Lowering the limit is part of the change, not of the next copy: trim the history now, so
        // the list the user sees is the list the app keeps. The refresh covers a limit that moved
        // without the field (an edited config file, an import, a defaults restore); the field's own
        // commit already shows what was typed.
        crate::clipboard::enforce_entry_limit();
        crate::settings::refresh_clipboard_max_entries_from_config();
    }
    if flags.windows_disabled {
        crate::overlay::reset_switcher();
    }

    if flags.thumbnails {
        crate::menu::set_thumbnail_mode(new.layout.thumbnails_enabled);
        crate::overlay::reset_switcher();
        if new.layout.thumbnails_enabled {
            crate::thumbnail::start();
        } else {
            crate::thumbnail::clear_runtime_cache();
            crate::thumbnail::stop_focused_prewarm_worker();
        }
    }

    if flags.focused_thumbnail_prewarm || flags.thumbnails {
        if new.layout.focused_thumbnail_prewarm && new.layout.thumbnails_enabled {
            crate::thumbnail::start_focused_prewarm_worker();
        } else {
            crate::thumbnail::stop_focused_prewarm_worker();
        }
    }

    if flags.show_app_name_in_cards {
        // The caption format changed: dismiss the overlay so the next summon rebuilds the
        // cards from the new signature (reusing them would keep the old captions).
        crate::overlay::reset_switcher();
    }

    if flags.show_footer_title || flags.status_bar_size {
        // The switch owns the footer band's height (`theme::footer_band_h` folds to zero while the
        // title is off), so a standing panel would keep the old geometry: the card viewport, the
        // document and the scroller are all sized from the band at summon time. Dismiss it instead
        // of repainting, and the next summon lays out against the new band.
        crate::overlay::reset_switcher();
    }

    if flags.show_other_desktops || flags.switcher_excluded_apps {
        // The candidate policy changed: the committed cards no longer describe what it admits, and
        // a collection already running under the old policy must not be applied or reused. One
        // recovery rule for both changes, in an order that matters:
        // 1. invalidate and discard the committed candidates first (generation, pending result,
        //    the candidate list itself, the full pass that repopulates it -- see
        //    `invalidate_collection_for_policy_change`), so nothing can show, navigate to or
        //    commit an old or partial card set;
        // 2. only then dismiss the overlay, because that involves AppKit and can re-enter.
        crate::window_refresh::invalidate_collection_for_policy_change();
        crate::overlay::reset_switcher();
    }

    if needs_in_place_control_sync(&flags) {
        // Keep an already-open settings window in sync in place, without activating the app or
        // rebuilding the window.
        crate::settings::refresh_switcher_keystroke_and_mouse_controls_from_config();
    }

    if flags.mouse {
        crate::mouse::resolve::invalidate_cache();
        // Through the device lane: the write and the property snapshot the settings page reads back
        // must not interleave with another apply (the lane owns both). It resolves the config itself,
        // so the cache invalidation above is what it sees.
        crate::mouse::device::request_pointer_reapply();
        // The tap is one HID stream for scrolling, pointer, button mappings AND gestures, so it
        // lives while either feature is on. Turning mouse control off leaves a gesture-only tap
        // installed, which is why this compares both switches.
        if old.mouse.enabled != new.mouse.enabled
            || old.mouse.gestures_enabled != new.mouse.gestures_enabled
            || matches!(source, ConfigChangeSource::Startup)
        {
            if crate::mouse::tap_wanted() {
                crate::mouse::start();
            } else if !matches!(source, ConfigChangeSource::Startup) {
                crate::mouse::stop();
            }
        }
        if old.mouse.enabled && !new.mouse.enabled {
            // The module's own behaviour left while the tap may stay for gestures: give back what a
            // held button still owns -- synthetic keys and modifiers, a system action's button
            // state, and the switcher session a mapping opened. `stop()` does this for the whole
            // tap; here only one feature leaves, so its own releases would never be delivered.
            crate::mouse::release_holds();
        }
        // Publish the gesture table on every mouse-section reload, not only at start: editing the
        // switch, the list or the exclusion list has to advance the epoch so a gesture in flight is
        // revoked instead of running the configuration it started under.
        crate::mouse::publish_gestures();
    }
    // The gesture switch has its own page, so its reload arrives with a flag of its own. It shares
    // the same publisher, which is what advances the epoch and revokes a gesture in flight.
    if flags.gestures && !flags.mouse {
        crate::mouse::publish_gestures();
    }

    // The pause gate must be settled BEFORE the clipboard can poll. `start()` records the current
    // pasteboard immediately (the existing "the first summon is not empty" behaviour), so a resume
    // whose baseline has not been adopted yet would backfill exactly the content the pause
    // promised to drop. Only a genuine pause->resume transition re-baselines; an ordinary startup
    // and an ordinary "enable" keep their documented record-current behaviour.
    if flags.clipboard_paused {
        // The ordering lives in `pause_gate_action`: paused outranks the master switch, so a
        // disable or a re-enable of a paused session is `Pause`/`Leave`, never a resume.
        match pause_gate_action(old.clipboard.paused, new.clipboard.paused) {
            PauseGateAction::Pause => {
                crate::clipboard::set_collection_paused(true);
            }
            PauseGateAction::Resume if crate::clipboard::set_collection_paused(false) => {
                // The baseline could not be established (no readable pasteboard). Keep every surface
                // in the paused state instead of claiming that recording resumed.
                if let Ok(mut w) = crate::config::CONFIG.write() {
                    w.clipboard.paused = true;
                }
                crate::config::persist_config_now();
                crate::settings::refresh_clipboard_pause_switch_from_config();
                crate::menu::refresh_clipboard_pause_item();
                crate::log_info!(
                    "Clipboard collection: resume failed (pasteboard unreadable), staying paused"
                );
            }
            PauseGateAction::Resume => {}
            PauseGateAction::Leave => {}
        }
    }

    if flags.clipboard_paused {
        // The panel's orb is built with the window; keep its glyph and label in step with the
        // effective state (a resume that failed above must leave it showing "paused"), and re-read
        // the settings switch so neither surface can disagree with the gate.
        crate::clipboard::refresh_pause_button();
        crate::settings::refresh_clipboard_pause_switch_from_config();
    }
    if rebuilds_settings_for_list_change(
        flags.clipboard_excluded_apps || flags.switcher_excluded_apps || flags.dock_excluded_apps,
        source,
    ) {
        // The list card is laid out from the list, so a change from an edited config file has to
        // rebuild the page. The settings UI's own edits already queue that rebuild themselves, and
        // startup is not a list change: `change_flags` marks this field true for every startup, so
        // queueing here would leave a rebuild request behind that runs on a later run-loop turn --
        // possibly while a smoke or the user is interacting with the page it replaces.
        crate::settings::rebuild_settings_content_deferred();
    }

    if flags.clipboard_enabled {
        if new.clipboard.enabled {
            crate::clipboard::start();
        } else if !matches!(source, ConfigChangeSource::Startup) {
            // Turning the switch off means "stop keeping records": the in-memory history and the
            // file/cache it was written to go with it (see the row's description).
            crate::clipboard::stop();
            crate::clipboard::clear_history_and_disk();
        }
    }

    // The panel's action switches change whether the tap must run at all, so they belong to the
    // SAME branch as the binding switches: publishing a snapshot that claims chords while the tap
    // is not running makes the switches look live while the keys still go to the app.
    if flags.key_bindings || flags.modifier || flags.clipboard_shortcut || flags.panel_actions {
        // Publish first, then start: a tap that begins between the two must never read a stale
        // table. The published config is the settled one, so a binding that had to yield is gone
        // from the table as well. Stopping with both groups off is the graceful direction.
        crate::key_bindings::publish(&effective);
        if crate::key_bindings::enabled_in(&effective)
            || crate::panel_actions::configured_in(&effective)
        {
            crate::key_bindings::start();
        } else if !matches!(source, ConfigChangeSource::Startup) {
            crate::key_bindings::stop();
        }
        // The tolerated hold modifier follows the trigger mode, so a mode change republishes too.
        let visible = crate::with_tab_state(|state_opt| {
            state_opt
                .as_ref()
                .is_some_and(|state| state.visible || state.pending_first_show)
        });
        crate::overlay::publish_panel_snapshot(visible);
    }
    if flags.keystroke_display {
        crate::keystroke_display::apply_config_change(old, new);
    }
    if flags.panel_actions {
        // Rebuild the tap-visible chord set. Visibility is read live here rather than cached: a
        // switch flipped while the panel is open must take effect on the very next key.
        let visible = crate::with_tab_state(|state_opt| {
            state_opt
                .as_ref()
                .is_some_and(|state| state.visible || state.pending_first_show)
        });
        crate::overlay::publish_panel_snapshot(visible);
    }
    if flags.updates {
        crate::updater::set_automatic_checks(new.updates.automatically_check);
        crate::updater::set_automatic_downloads(new.updates.automatically_download);
    }
    // The menu model carries final titles, so a locale change has to rebuild it even though no
    // finder_menu field changed: the extension would otherwise keep the previous language.
    if flags.finder_menu || flags.locale {
        // The extension renders the model the main app owns: push the rebuilt one so the next
        // context menu reflects the new settings, without waiting for a restart.
        crate::finder_menu::broadcast_model();
    }

    // Keep the status-bar service toggles current for changes made in Settings or by reload.
    crate::menu::refresh_service_menu();
    // The boundary over the full synchronous apply path, so a change that lost its rebuild (a
    // panel-material switch) can be compared against one that still rebuilds.
    crate::log_debug!(
        "[config] applied source={:?} in {}ms",
        source,
        started.elapsed().as_millis()
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn identical_configs_are_noop() {
        let cfg = Config::default();
        assert_eq!(
            change_flags(&cfg, &cfg, ConfigChangeSource::Settings),
            ChangeFlags::default()
        );
    }

    /// An open settings window must follow a reload: the Gestures page draws the trail and hint
    /// switches, so a reload that only flips one of them has to reach the in-place refresh, and
    /// that refresh has to WRITE the page. Both halves are asserted here, because either one alone
    /// leaves the window showing a state the next stroke will not obey.
    #[test]
    fn a_trail_or_hint_reload_reaches_the_in_place_refresh_of_the_gestures_page() {
        for set in [
            |c: &mut Config| c.mouse.gesture_show_trail = false,
            |c: &mut Config| c.mouse.gesture_show_hint = false,
        ] {
            let old = Config::default();
            let mut new = old.clone();
            set(&mut new);
            // ROUTING: the reload asks for the in-place refresh at all.
            let flags = change_flags(&old, &new, ConfigChangeSource::Reload);
            assert!(flags.gestures, "a presentation switch must be its own flag");
            assert!(
                needs_in_place_control_sync(&flags),
                "a gesture presentation switch must reach the in-place refresh"
            );
            // DESTINATION: the refresh writes the page. The page's own tests assert that its
            // description carries both switches, which is what makes this write reach them.
            assert!(IN_PLACE_REFRESH_PAGES.contains(&crate::settings::SettingsPageId::Gestures));
        }
    }

    /// A switcher exclusion edit is a candidate-policy change: it invalidates the committed
    /// candidates (through the shared `show_other_desktops` recovery path) and the settings list card
    /// follows the same rebuild rule as the clipboard's. A startup does neither -- the collection
    /// reads the configuration directly, so a startup flag would only queue pointless work.
    #[test]
    fn a_switcher_exclusion_change_is_a_policy_change_but_a_startup_is_not() {
        let old = Config::default();
        let mut new = old.clone();
        new.windows.excluded_apps = vec!["com.apple.Safari".into()];

        let settings = change_flags(&old, &new, ConfigChangeSource::Settings);
        assert!(settings.switcher_excluded_apps);
        assert!(
            !settings.show_other_desktops,
            "the two policy fields have their own flags: a failure in one must not hide the other"
        );
        // The page's own edit queues its rebuild itself, so the apply pass must not queue a second
        // one; an external change (reload / restore / menu) must.
        assert!(!rebuilds_settings_for_list_change(
            settings.switcher_excluded_apps,
            ConfigChangeSource::Settings
        ));
        assert!(rebuilds_settings_for_list_change(
            settings.switcher_excluded_apps,
            ConfigChangeSource::Reload
        ));
        assert!(!rebuilds_settings_for_list_change(
            settings.switcher_excluded_apps,
            ConfigChangeSource::Startup
        ));

        // Not startup-gated: an identical startup config queues nothing, while a launch whose file
        // really states a different list (as `show_other_desktops` already behaves) is a change.
        assert!(!change_flags(&old, &old, ConfigChangeSource::Startup).switcher_excluded_apps);
        assert!(change_flags(&old, &new, ConfigChangeSource::Startup).switcher_excluded_apps);

        // The setting is its own flag: a sibling windows change does not set it.
        let mut sibling = old.clone();
        sibling.windows.show_minimized = true;
        assert!(!change_flags(&old, &sibling, ConfigChangeSource::Settings).switcher_excluded_apps);
    }

    #[test]
    fn only_a_real_list_change_rebuilds_the_settings_content() {
        // Startup sets `clipboard_excluded_apps` on every launch, so queueing a rebuild there left a
        // request that ran on a later run-loop turn -- which replaced the settings page while a smoke
        // (or the user) was interacting with it. The settings UI's own edits already queue theirs.
        assert!(!rebuilds_settings_for_list_change(
            false,
            ConfigChangeSource::Reload
        ));
        assert!(!rebuilds_settings_for_list_change(
            true,
            ConfigChangeSource::Startup
        ));
        assert!(!rebuilds_settings_for_list_change(
            true,
            ConfigChangeSource::Settings
        ));
        // A real external change still rebuilds: an edited config file, a restore, or the menu.
        assert!(rebuilds_settings_for_list_change(
            true,
            ConfigChangeSource::Reload
        ));
        assert!(rebuilds_settings_for_list_change(
            true,
            ConfigChangeSource::RestoreDefaults
        ));
        assert!(rebuilds_settings_for_list_change(
            true,
            ConfigChangeSource::Menu
        ));
    }
    #[test]
    fn a_panel_action_switch_changes_alone_and_republishes() {
        // Each of the four switches must be detected on its own: a flag that only fired when two
        // changed would leave the tap claiming a chord the user had just switched off.
        for set in [
            |c: &mut Config| c.windows.panel_close_enabled = true,
            |c: &mut Config| c.windows.panel_minimize_enabled = true,
            |c: &mut Config| c.windows.panel_hide_enabled = true,
            |c: &mut Config| c.windows.panel_quit_enabled = true,
        ] {
            let old = Config::default();
            let mut new = old.clone();
            set(&mut new);
            let flags = change_flags(&old, &new, ConfigChangeSource::Settings);
            assert!(
                flags.panel_actions,
                "a panel action switch must be detected"
            );
            assert!(needs_in_place_control_sync(&flags));
        }
        // Toggling one back off is a change too.
        let mut on = Config::default();
        on.windows.panel_quit_enabled = true;
        let mut off = on.clone();
        off.windows.panel_quit_enabled = false;
        assert!(change_flags(&on, &off, ConfigChangeSource::Settings).panel_actions);
    }

    #[test]
    fn enabled_service_changes_are_detected() {
        let old = Config::default();
        let mut new = old.clone();
        new.mouse.enabled = true;
        new.clipboard.enabled = true;
        new.key_bindings.enabled = true;
        let flags = change_flags(&old, &new, ConfigChangeSource::Settings);
        assert!(flags.mouse && flags.clipboard_enabled && flags.key_bindings);
    }

    /// The entry limit is its own flag: a change only to it must reach the branch that trims the
    /// history immediately (and refreshes an open settings page), without waking the clipboard
    /// gate, the shortcut recorder or any other clipboard surface.
    #[test]
    fn a_clipboard_max_entries_change_is_detected_alone() {
        let old = Config::default();
        let mut lower = old.clone();
        lower.clipboard.max_entries = 20;
        let flags = change_flags(&old, &lower, ConfigChangeSource::Settings);
        assert!(flags.clipboard_max_entries, "a lowered limit is a change");
        assert!(!flags.clipboard_enabled);
        assert!(!flags.clipboard_shortcut);
        assert!(!flags.clipboard_paused);
        assert!(!flags.clipboard_image_rows);

        // Raising it is the same flag: the history is not trimmed, but an open page must show the
        // committed number.
        let mut higher = old.clone();
        higher.clipboard.max_entries = 300;
        assert!(change_flags(&old, &higher, ConfigChangeSource::Settings).clipboard_max_entries);

        // A different clipboard field must not raise it.
        let mut other = old.clone();
        other.clipboard.image_rows = 3;
        assert!(!change_flags(&old, &other, ConfigChangeSource::Settings).clipboard_max_entries);
    }

    #[test]
    fn disabling_qr_recognition_invalidates_queued_scans_in_the_apply_path() {
        let source = include_str!("runtime_config.rs");
        let body_start = source
            .find("pub(crate) fn apply_config_change")
            .expect("apply_config_change is in this file");
        let body = &source[body_start..];
        let body_end = body.find("\n#[cfg(test)]").unwrap_or(body.len());
        let body = &body[..body_end];
        assert!(
            body.contains("old.clipboard.recognize_qr_codes && !new.clipboard.recognize_qr_codes")
        );
        assert!(body.contains("note_barcode_recognition_disabled()"));
    }

    #[test]
    fn a_glass_tint_change_is_visual_and_synced_in_place() {
        let base = Config::default();
        let mut new = base.clone();
        new.appearance.glass_tint_enabled = !base.appearance.glass_tint_enabled;
        let flags = change_flags(&base, &new, ConfigChangeSource::Settings);
        assert!(flags.visual, "the panels repaint with the new tint");
        assert!(flags.glass_tint, "the tint change is detected on its own");
        assert!(!flags.panel_material);
        assert!(!flags.settings_appearance);
        assert!(!settings_window_rebuild_required(&base, &new));
        assert!(change_needs_in_place_control_sync(&base, &new));
    }

    /// AppKit does not repaint a passive panel's active/inactive glass state in place. The tint
    /// branch therefore drops the cached keystroke window before the ordinary visual refresh; a
    /// missing call would leave the HUD in the previous recipe until restart.
    #[test]
    fn the_glass_tint_branch_recreates_the_cached_hud_before_the_visual_refresh() {
        let source = include_str!("runtime_config.rs");
        let body_start = source
            .find("pub(crate) fn apply_config_change")
            .expect("apply_config_change is in this file");
        let body = &source[body_start..];
        let body_end = body.find("\n#[cfg(test)]").unwrap_or(body.len());
        let body = &body[..body_end];
        let branch = body
            .find("if flags.glass_tint {")
            .expect("the glass-tint branch exists");
        let drop = body
            .find("keystroke_display::drop_cached_panel")
            .expect("the branch drops the cached HUD window");
        let refresh = body
            .find("apply_theme_and_locale_refresh")
            .expect("the visual refresh exists");
        assert!(branch < drop && drop < refresh);
    }

    /// A panel-material change must not rebuild the settings content -- the material's only
    /// structural effect (the glass-style row) reflows in place. The fields painted into the
    /// window's own layers, and the locale, still rebuild; fonts and layout still never do.
    #[test]
    fn panel_material_changes_do_not_rebuild_but_baked_appearance_does() {
        let base = Config::default();
        let mutate = |f: fn(&mut Config)| {
            let mut new = base.clone();
            f(&mut new);
            new
        };

        let material = mutate(|cfg| cfg.appearance.panel_material = "frost".into());
        let flags = change_flags(&base, &material, ConfigChangeSource::Settings);
        assert!(flags.panel_material, "the material change was not detected");
        assert!(
            !flags.settings_appearance,
            "a panel-material change must not set the settings-appearance rebuild flag"
        );
        assert!(!settings_window_rebuild_required(&base, &material));

        // Material mixed with a field no narrow sync covers (logging) still must not rebuild: the
        // import/restore replay refills the controls in place for exactly this case. Use a level
        // that genuinely differs from the default, or the "mix" would change nothing.
        let mut mixed = material.clone();
        mixed.logging.level = if base.logging.level == "debug" {
            "info".into()
        } else {
            "debug".into()
        };
        assert_ne!(mixed.logging.level, base.logging.level);
        assert!(!settings_window_rebuild_required(&base, &mixed));

        // A glass-style change refreshes the installed material through the visual path; it is not
        // itself a structural panel-material change.
        let glass_style = mutate(|cfg| cfg.appearance.glass_style = "clear".into());
        assert!(
            !change_flags(&base, &glass_style, ConfigChangeSource::Settings).panel_material,
            "regular/clear is a live glass property, not a different material implementation"
        );

        for (label, new) in [
            ("theme", mutate(|cfg| cfg.appearance.theme = "dark".into())),
            (
                "glass style",
                mutate(|cfg| cfg.appearance.glass_style = "clear".into()),
            ),
            (
                "corner radius",
                mutate(|cfg| cfg.appearance.corner_radius = 12.0),
            ),
            ("locale", mutate(|cfg| cfg.i18n.locale = "zh-Hans".into())),
        ] {
            assert!(
                settings_window_rebuild_required(&base, &new),
                "{label} must rebuild the settings content"
            );
        }

        // Fonts and layout stay out: a slider drag must not rebuild.
        assert!(!settings_window_rebuild_required(
            &base,
            &mutate(|cfg| cfg.fonts.status_bar_size += 1.0)
        ));
        assert!(!settings_window_rebuild_required(
            &base,
            &mutate(|cfg| cfg.layout.card_text_size += 1.0)
        ));
    }

    /// Any part of the binding feature republishes the engine: the master switch, a row switch, or
    /// an edit to the list itself.
    /// The coordination has to run for all three inputs, and only for them.
    /// Every consumer of a settled field inside `apply_config_change` must read the coordinated
    /// copy: a new one reading the requested config would cache or paint a value the runtime does
    /// not use (the onboarding hint did exactly that). Source-scanning, like the motion-token test.
    #[test]
    fn settled_fields_are_read_from_the_effective_config() {
        let source = include_str!("runtime_config.rs");
        let body_start = source
            .find("pub(crate) fn apply_config_change")
            .expect("apply_config_change is in this file");
        let body = &source[body_start..];
        let body_end = body.find("\n#[cfg(test)]").unwrap_or(body.len());
        let body = &body[..body_end];
        for line in body.lines() {
            if line.contains("clipboard.shortcut") || line.contains("key_bindings") {
                assert!(
                    !line.contains("new."),
                    "settled field read from the requested config: {line}"
                );
                assert!(
                    !line.contains("new:"),
                    "settled field read from the requested config: {line}"
                );
            }
        }
    }

    #[test]
    fn reserved_shortcut_coordination_covers_modifier_clipboard_and_bindings() {
        let base = Config::default();
        let flags_for = |mutate: fn(&mut Config)| {
            let mut new = base.clone();
            mutate(&mut new);
            change_flags(&base, &new, ConfigChangeSource::Settings)
        };
        assert!(needs_reserved_shortcut_coordination(&flags_for(|cfg| {
            cfg.keyboard.modifier = "option".into()
        })));
        assert!(needs_reserved_shortcut_coordination(&flags_for(|cfg| {
            cfg.clipboard.shortcut = "cmd+shift+v".into()
        })));
        assert!(needs_reserved_shortcut_coordination(&flags_for(|cfg| {
            cfg.key_bindings.items.as_mut().unwrap()[0].trigger = "option+j".into()
        })));
        // An unrelated change must not pay for it.
        assert!(!needs_reserved_shortcut_coordination(&flags_for(|cfg| {
            cfg.appearance.theme = "dark".into()
        })));
    }

    /// A switcher-modifier change must rebuild the Gestures page, in BOTH directions.
    ///
    /// The page decides which Tab chords its popup offers, and marks a row whose own chord the
    /// switcher shadows, while it is BUILT. The in-place refresh writes field controls only, so
    /// without the rebuild an open page kept offering a chord the switcher had just taken (and
    /// kept hiding one it had just released).
    #[test]
    fn a_switcher_modifier_change_requires_the_gestures_page_rebuild_in_both_directions() {
        let base = Config::default();
        for (from, to) in [("command", "control"), ("control", "command")] {
            let mut old = base.clone();
            old.keyboard.modifier = from.into();
            let mut new = old.clone();
            new.keyboard.modifier = to.into();
            let flags = change_flags(&old, &new, ConfigChangeSource::Settings);
            assert!(
                gestures_page_needs_rebuild(&flags),
                "{from} -> {to} must rebuild the Gestures page"
            );
            // It is this rebuild and no other: an unrelated edit does not pay for a page rebuild.
            let mut unrelated = old.clone();
            unrelated.mouse.gesture_show_trail = !old.mouse.gesture_show_trail;
            let flags = change_flags(&old, &unrelated, ConfigChangeSource::Settings);
            assert!(!gestures_page_needs_rebuild(&flags));
        }
    }

    /// The rebuild decision is only half the wiring: `apply_config_change` must actually take it,
    /// or a modifier change leaves the built Gestures page describing the previous chord. Scanned
    /// from the source, like the motion-token and settled-field assertions -- a removed call would
    /// otherwise pass every behavioural test, because those rebuild the page themselves.
    #[test]
    fn the_modifier_branch_rebuilds_the_gestures_page() {
        let source = include_str!("runtime_config.rs");
        let body_start = source
            .find("pub(crate) fn apply_config_change")
            .expect("apply_config_change is in this file");
        let body = &source[body_start..];
        let body_end = body.find("\n#[cfg(test)]").unwrap_or(body.len());
        let body = &body[..body_end];
        let modifier_branch = body
            .split("if flags.modifier {")
            .nth(1)
            .expect("the modifier branch is in apply_config_change");
        let branch = &modifier_branch[..modifier_branch
            .find("\n    }")
            .unwrap_or(modifier_branch.len())];
        assert!(
            branch.contains("set_shortcut_mode"),
            "the branch still arms the runtime mode: {branch}"
        );
        // B policy: the branch must be able to REFUSE the change (a chord a gesture owns), and the
        // refusal must put the stored value back, refresh the control and say why.
        assert!(
            branch.contains("modifier_change_is_refused")
                && branch.contains("refuse_modifier_change"),
            "the branch must offer the refusal: {branch}"
        );
        // The refusal itself: stored value put back, control refreshed, copy shown.
        let helper_start = source
            .find("fn refuse_modifier_change")
            .expect("the refusal helper is in this file");
        let helper = &source[helper_start..];
        let helper = &helper[..helper.find("\n}\n").unwrap_or(helper.len())];
        for required in [
            "CONFIG.write",
            "persist_config_now",
            "refresh_switcher_keystroke_and_mouse_controls_from_config",
            "switcher_modifier_conflict_message",
            "show_refused",
        ] {
            assert!(
                helper.contains(required),
                "the refusal must {required}: {helper}"
            );
        }
        assert!(
            branch.contains("gestures_page_needs_rebuild")
                && branch.contains("rebuild_gestures_page_after_switcher_modifier_change"),
            "a modifier change must rebuild the Gestures page: {branch}"
        );
        // The reverse conflict is reported where the change happens: the row that explains it is
        // on another page, and the switcher's modifier is global.
        assert!(
            branch.contains("announce_gestures_shadowed_by_switcher"),
            "a modifier change must report the gestures it shadows: {branch}"
        );
        // And the helper really performs the deferred, scroll-preserving rebuild.
        let settings = include_str!("settings.rs");
        let helper_start = settings
            .find("pub(crate) fn rebuild_gestures_page_after_switcher_modifier_change")
            .expect("the settings helper exists");
        let helper = &settings[helper_start..];
        let helper = &helper[..helper.find("\n}").unwrap_or(helper.len())];
        assert!(
            helper.contains("rebuild_settings_content_deferred_keeping_scrolls"),
            "the helper rebuilds deferred and keeps the scroll positions: {helper}"
        );
        // A rebuild recreates every page, so the position of the page the user is LOOKING at has
        // to be part of the record -- otherwise a modifier change made from the Switcher page
        // throws that page to the top.
        assert!(
            helper.contains("current_settings_page"),
            "the helper keeps the visible page in place: {helper}"
        );
        assert!(
            helper.contains("SettingsPageId::Gestures"),
            "the helper still rebuilds the Gestures page: {helper}"
        );
    }

    /// B policy: the switcher may not take a chord a configured gesture already uses.
    ///
    /// The two directions are symmetric (a refused pick in the gesture popup, a refused modifier
    /// here), so this predicate is what makes the second one "not apply". Only a change the USER
    /// made is refused: a file, an import or a restore states a whole configuration and is honoured.
    #[test]
    fn a_switcher_modifier_change_is_refused_when_a_gesture_owns_the_chord() {
        let row = |gesture: &str, binding: &str| crate::config::GestureBinding {
            gesture: gesture.into(),
            button: 2,
            binding: binding.into(),
            enabled: true,
        };
        let base = Config::default();
        let with_gesture = |binding: &str| {
            let mut cfg = base.clone();
            cfg.mouse.gestures = vec![row("r", binding)];
            cfg
        };
        let switched = |cfg: &Config, modifier: &str| {
            let mut next = cfg.clone();
            next.keyboard.modifier = modifier.into();
            next
        };

        // Control+Tab may not be taken while a gesture uses it...
        let ordered = with_gesture("ctrl+tab");
        for source in [ConfigChangeSource::Settings, ConfigChangeSource::Menu] {
            assert!(
                modifier_change_is_refused(source, &base, &switched(&ordered, "control")),
                "{source:?} must refuse"
            );
        }
        // ...but a file or a restore is the user's own statement about the whole configuration.
        for source in [
            ConfigChangeSource::Reload,
            ConfigChangeSource::Startup,
            ConfigChangeSource::RestoreDefaults,
        ] {
            assert!(
                !modifier_change_is_refused(source, &base, &switched(&ordered, "control")),
                "{source:?} is honoured as written"
            );
        }
        // A device layer counts: the modifier is global.
        let mut layered = base.clone();
        layered.mouse.gesture_devices = vec![crate::config::GestureLayer {
            gestures: vec![row("u", "ctrl+tab")],
            ..Default::default()
        }];
        assert!(modifier_change_is_refused(
            ConfigChangeSource::Settings,
            &base,
            &switched(&layered, "control")
        ));
        // Only the EXACT chord: Control+Shift+Tab is not a conflict with Control+Tab, so it blocks
        // nothing (the user's decision -- the shifted chord is a target of its own).
        let mut shifted = base.clone();
        shifted.mouse.gestures = vec![row("u", "ctrl+shift+tab")];
        for modifier in ["control", "command", "option"] {
            assert!(!modifier_change_is_refused(
                ConfigChangeSource::Settings,
                &base,
                &switched(&shifted, modifier)
            ));
        }
        // Moving to a modifier that owns NO gesture chord is allowed, even out of a conflicting
        // state -- otherwise a hand-written conflict could never be escaped from the UI.
        let stuck = switched(&ordered, "control");
        assert!(!modifier_change_is_refused(
            ConfigChangeSource::Settings,
            &stuck,
            &switched(&stuck, "command")
        ));
        // An unrelated chord does not block the switcher, and neither does keeping the value.
        let harmless = with_gesture("cmd+q");
        assert!(!modifier_change_is_refused(
            ConfigChangeSource::Settings,
            &base,
            &switched(&harmless, "control")
        ));
        assert!(!modifier_change_is_refused(
            ConfigChangeSource::Settings,
            &switched(&ordered, "control"),
            &switched(&ordered, "control")
        ));
        // The other direction of the pair: a hand-written Command+Tab gesture blocks Command+Tab
        // (the default is Command, so the change has to come FROM another value).
        let cmd_tab_gesture = with_gesture("cmd+tab");
        let from_option = switched(&cmd_tab_gesture, "option");
        assert!(modifier_change_is_refused(
            ConfigChangeSource::Settings,
            &from_option,
            &switched(&cmd_tab_gesture, "command")
        ));
    }

    #[test]
    fn binding_changes_are_detected_for_switches_and_list_edits() {
        let old = Config::default();
        for mutate in [
            (|cfg: &mut Config| cfg.key_bindings.enabled = true) as fn(&mut Config),
            |cfg: &mut Config| {
                cfg.key_bindings.items.as_mut().unwrap()[0].enabled = false;
            },
            |cfg: &mut Config| {
                cfg.key_bindings.items.as_mut().unwrap()[0].trigger = "option+j".into();
            },
        ] {
            let mut new = old.clone();
            mutate(&mut new);
            let flags = change_flags(&old, &new, ConfigChangeSource::Settings);
            assert!(flags.key_bindings, "a binding change was not detected");
        }
        assert!(!change_flags(&old, &old.clone(), ConfigChangeSource::Settings).key_bindings);
    }

    #[test]
    fn clipboard_shortcut_changes_are_detected_independently_of_the_master_switch() {
        let old = Config::default();
        let mut new = old.clone();
        new.clipboard.shortcut = "cmd+shift+v".into();
        let flags = change_flags(&old, &new, ConfigChangeSource::Settings);
        assert!(flags.clipboard_shortcut);
        assert!(!flags.clipboard_enabled);
    }

    #[test]
    fn separate_clear_all_changes_are_detected_in_both_directions_alone() {
        // The reload path keys the picker relayout and the settings-switch sync off this flag
        // alone: it must fire in both directions and stay silent for unrelated fields.
        let old = Config::default();
        let mut on = old.clone();
        on.clipboard.separate_clear_all = true;
        let flags_on = change_flags(&old, &on, ConfigChangeSource::Reload);
        assert!(
            flags_on.clipboard_clear_actions,
            "off -> on must be detected"
        );
        assert!(
            !flags_on.clipboard_enabled && !flags_on.clipboard_shortcut && !flags_on.visual,
            "no unrelated flag may fire"
        );
        assert!(
            !needs_in_place_control_sync(&flags_on),
            "the switch sync is targeted, not a full settings-page rebuild"
        );
        let flags_off = change_flags(&on, &old, ConfigChangeSource::Reload);
        assert!(
            flags_off.clipboard_clear_actions,
            "on -> off must be detected"
        );
    }

    #[test]
    fn a_thumbnail_size_change_alone_resyncs_the_open_settings_window() {
        // Only `layout.thumbnail_size` changes: the overlay picks it up on its next layout, and the
        // settings page must follow in place or it keeps showing the old size.
        let old = Config::default();
        let mut new = old.clone();
        new.layout.thumbnail_size = "85".into();
        let flags = change_flags(&old, &new, ConfigChangeSource::Settings);
        assert!(flags.thumbnail_size, "the field change must be detected");
        assert!(flags.visual, "the overlay repaints from the new size");
        assert!(
            !flags.thumbnails
                && !flags.focused_thumbnail_prewarm
                && !flags.modifier
                && !flags.mouse
                && !flags.keystroke_display,
            "no other service changed"
        );
        assert!(
            needs_in_place_control_sync(&flags),
            "the thumbnail size alone must trigger the in-place control sync"
        );
        assert!(
            !needs_in_place_control_sync(&ChangeFlags::default()),
            "an empty change set must not resync anything"
        );
    }

    #[test]
    fn the_dock_click_action_change_flags_the_tap_mode_and_the_settings_sync() {
        let old = Config::default();
        let mut new = old.clone();
        new.dock_preview.frontmost_icon_click_action = "hide".into();
        let flags = change_flags(&old, &new, ConfigChangeSource::Settings);
        assert!(flags.dock_hide_click);
        assert!(!flags.dock_preview && !flags.dock_peek && !flags.dock_cards_per_row);
        assert!(needs_in_place_control_sync(&flags));
    }

    #[test]
    fn the_dock_exclusion_change_drops_the_panel_and_rebuilds_the_settings_list() {
        let old = Config::default();
        let mut new = old.clone();
        new.dock_preview.excluded_apps = vec!["com.example.DockOnly".into()];
        let flags = change_flags(&old, &new, ConfigChangeSource::Settings);
        assert!(flags.dock_excluded_apps);
        assert!(
            !flags.switcher_excluded_apps,
            "the Dock-only list must not invalidate switcher candidates"
        );
        assert!(!flags.dock_preview && !flags.dock_peek && !flags.dock_cards_per_row);
        assert!(!needs_in_place_control_sync(&flags));
        assert!(!rebuilds_settings_for_list_change(
            flags.dock_excluded_apps,
            ConfigChangeSource::Settings
        ));
        assert!(rebuilds_settings_for_list_change(
            flags.dock_excluded_apps,
            ConfigChangeSource::Reload
        ));
        assert!(!rebuilds_settings_for_list_change(
            flags.dock_excluded_apps,
            ConfigChangeSource::Startup
        ));

        // The flag alone would not invalidate a collection already in flight: the apply branch has
        // to take the policy-change path, which advances the preview request epoch even when no
        // panel is visible yet. Scan the source because exercising that epoch requires AppKit.
        let source = include_str!("runtime_config.rs");
        let body_start = source
            .find("pub(crate) fn apply_config_change")
            .expect("apply_config_change is in this file");
        let body = &source[body_start..];
        let body_end = body
            .find(
                "
#[cfg(test)]",
            )
            .unwrap_or(body.len());
        assert!(
            body[..body_end].contains("hide_for_policy_change"),
            "the Dock exclusion flag must invalidate in-flight preview collections"
        );
        assert!(
            body[..body_end].contains("flags.dock_excluded_apps || flags.switcher_excluded_apps"),
            "either list feeding the Dock pass must invalidate in-flight preview collections"
        );
        assert!(
            body[..body_end].contains(
                "|| flags.switcher_excluded_apps
        || matches!(source, ConfigChangeSource::Startup)"
            ),
            "a switcher-list-only edit must reach the Dock apply branch"
        );

        // The switcher list is part of the same directed Dock policy too. Editing it still has its
        // own switcher-candidate invalidation; the Dock hide is additive, not a replacement.
        let mut inherited = old.clone();
        inherited.windows.excluded_apps = vec!["com.example.Switcher".into()];
        let inherited_flags = change_flags(&old, &inherited, ConfigChangeSource::Settings);
        assert!(inherited_flags.switcher_excluded_apps);
        assert!(!inherited_flags.dock_excluded_apps);
    }

    #[test]
    fn the_dock_list_mode_change_flags_the_layout_drop_and_the_settings_sync() {
        // The list-mode switch decides the panel's mode: like the threshold, a flip must reach the
        // layout-drop path and the open settings window, and nothing else.
        let old = Config::default();
        let mut new = old.clone();
        new.dock_preview.list_mode = true;
        let flags = change_flags(&old, &new, ConfigChangeSource::Settings);
        assert!(flags.dock_list_mode);
        assert!(!flags.dock_preview && !flags.dock_peek && !flags.dock_cards_per_row);
        assert!(needs_in_place_control_sync(&flags));
    }

    #[test]
    fn the_clipboard_image_rows_change_flags_the_rebuild_and_the_settings_sync() {
        let old = crate::config::Config::default();
        let mut new = old.clone();
        new.clipboard.image_rows = 3;
        let flags = change_flags(&old, &new, ConfigChangeSource::Settings);
        assert!(flags.clipboard_image_rows);
        assert!(needs_in_place_control_sync(&flags));
    }

    #[test]
    fn the_qr_recognition_switch_flags_the_clipboard_repaint() {
        let old = crate::config::Config::default();
        let mut new = old.clone();
        new.clipboard.recognize_qr_codes = !old.clipboard.recognize_qr_codes;
        let flags = change_flags(&old, &new, ConfigChangeSource::Settings);
        assert!(flags.clipboard_recognize_qr_codes);
        assert!(needs_in_place_control_sync(&flags));
        assert!(!flags.clipboard_image_rows && !flags.clipboard_enabled);
        let reverse = change_flags(&new, &old, ConfigChangeSource::Settings);
        assert!(reverse.clipboard_recognize_qr_codes);
        assert!(needs_in_place_control_sync(&reverse));
    }

    #[test]
    fn other_desktop_switch_changes_are_detected_alone() {
        // The switch alone must dismiss the overlay (the cards it was built from no longer describe
        // what is admitted) without touching any other service.
        let old = Config::default();
        let mut new = old.clone();
        new.windows.show_other_desktops = !old.windows.show_other_desktops;
        let flags = change_flags(&old, &new, ConfigChangeSource::Settings);
        assert!(flags.show_other_desktops);
        assert!(
            !flags.show_app_name_in_cards
                && !flags.mouse
                && !flags.thumbnails
                && !flags.clipboard_enabled
        );
    }

    /// A change to either update switch — a reload, an import or a defaults restore — has to
    /// reach the two described rows on the About page; without `flags.updates` in the sync
    /// predicate the open page keeps showing the old values.
    #[test]
    fn an_updates_field_change_refreshes_the_open_about_page() {
        let old = Config::default();
        let mut check = old.clone();
        check.updates.automatically_check = !old.updates.automatically_check;
        assert!(change_flags(&old, &check, ConfigChangeSource::Settings).updates);
        assert!(change_needs_in_place_control_sync(&old, &check));
        let mut download = old.clone();
        download.updates.automatically_download = !old.updates.automatically_download;
        assert!(change_flags(&old, &download, ConfigChangeSource::Settings).updates);
        assert!(change_needs_in_place_control_sync(&old, &download));
    }

    /// Every Finder Menu field is detected on its own: the extension only learns about a change
    /// when the model is broadcast, and an open Settings page must follow in place.
    #[test]
    fn finder_menu_changes_broadcast_the_model_and_sync_the_open_page() {
        let old = Config::default();
        let mutate = |f: fn(&mut Config)| {
            let mut new = old.clone();
            f(&mut new);
            new
        };
        // The default copy_path is on, so turning it off is the change.
        let copy_path_off = mutate(|cfg| cfg.finder_menu.copy_path = false);
        let cases = [
            ("enabled", mutate(|cfg| cfg.finder_menu.enabled = true)),
            (
                "layout",
                mutate(|cfg| cfg.finder_menu.layout = "flat".into()),
            ),
            ("copy path", copy_path_off),
            (
                "file types",
                mutate(|cfg| {
                    cfg.finder_menu
                        .new_file_types
                        .retain(|value| value != "json")
                }),
            ),
            (
                "terminals",
                mutate(|cfg| {
                    cfg.finder_menu.terminals =
                        vec!["com.apple.Terminal".into(), "com.googlecode.iterm2".into()]
                }),
            ),
        ];
        for (label, new) in cases {
            let flags = change_flags(&old, &new, ConfigChangeSource::Settings);
            assert!(flags.finder_menu, "{label} must be detected");
            assert!(
                needs_in_place_control_sync(&flags),
                "{label} must resync the open settings page"
            );
        }
        assert!(!change_flags(&old, &old.clone(), ConfigChangeSource::Settings).finder_menu);
    }

    #[test]
    fn keystroke_display_changes_are_detected_without_enabling_other_services() {
        let old = Config::default();
        let mut new = old.clone();
        new.keystroke_display.enabled = true;
        let flags = change_flags(&old, &new, ConfigChangeSource::Settings);
        assert!(flags.keystroke_display);
        assert!(!flags.mouse && !flags.clipboard_enabled && !flags.key_bindings);
    }
    /// A reload that changes ONLY `layout.show_app_name_in_cards` must still ask for an in-place
    /// refresh, or an open settings window keeps showing the old switch state while the cards
    /// follow the new value.
    #[test]
    fn changing_only_the_card_switch_still_refreshes_the_settings_controls() {
        let old = Config::default();
        let mut new = old.clone();
        new.layout.show_app_name_in_cards = !old.layout.show_app_name_in_cards;
        let flags = change_flags(&old, &new, ConfigChangeSource::Reload);
        assert!(
            flags.show_app_name_in_cards,
            "the change flag must see the switch and nothing else"
        );
        assert!(
            needs_in_place_control_sync(&flags),
            "a standalone card-switch change must refresh the settings controls"
        );
        // Counter-example: an unchanged config asks for no refresh at all.
        assert!(!needs_in_place_control_sync(&change_flags(
            &old,
            &old.clone(),
            ConfigChangeSource::Reload
        )));
    }
}
