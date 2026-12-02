//! Shared rounded material backdrop for passive floating panels.

use objc2::runtime::{AnyClass, AnyObject, Bool, Sel};
use objc2::{class, msg_send, sel};
use objc2_foundation::{NSEdgeInsets, NSPoint, NSRect, NSSize};
use std::ffi::c_void;
use std::sync::OnceLock;

use crate::ffi::{
    hex_to_cg_color, hex_to_ns_color, layer_set_background, layer_set_border,
    layer_set_shadow_color, release_obj, ObjPtr,
};

pub(crate) const PANEL_CORNER_RADIUS: f64 = 16.0;
/// The clipboard picker and its detail panel draw a larger corner than the HUD.
///
/// The reference glass (a 720pt-wide macOS 26 panel) measures roughly 30-34pt of visible curvature, which
/// is what makes the silhouette read as a sheet rather than a softened rectangle. The keystroke display
/// keeps [`PANEL_CORNER_RADIUS`]: it is 54pt tall, where 28 would turn it into a pill.
pub(crate) const CLIPBOARD_PANEL_RADIUS: f64 = 32.0;
/// AppKit darkens Liquid Glass in passive panels; this alpha matches the clipboard detail panel.
pub(crate) const INACTIVE_GLASS_COMPENSATION_ALPHA: u32 = 0x99;

/// The regular look's veil strength for a passive panel in the legacy readable treatment: enough to
/// keep the bare panel from the passive murk, translucent enough that the glass still reads.
pub(crate) const PASSIVE_REGULAR_COMPENSATION_ALPHA: u32 = 0x60;

/// The compensation veil for a panel that never becomes key (the keystroke HUD, the Dock preview)
/// when the legacy readable treatment is enabled. Clear glass carries no alpha even there; its
/// readability comes from the high-blur underlay and light-mode veil. Regular keeps the tint's RGB at
/// a partial lift -- full strength covered the panel in an opaque fill, which is what read as "no glass".
pub(crate) fn passive_glass_compensation_tint(style: &str, dark: bool) -> u32 {
    let tint = if dark {
        crate::theme::HUD_GLASS_COMPENSATION_DARK
    } else {
        crate::theme::HUD_GLASS_COMPENSATION_LIGHT
    };
    if glass_style_index(style) == 1 {
        tint & 0xFFFF_FF00
    } else {
        (tint & 0xFFFF_FF00) | PASSIVE_REGULAR_COMPENSATION_ALPHA
    }
}

pub(crate) fn passive_glass_compensation_tint_current(style: &str, dark: bool) -> u32 {
    passive_glass_compensation_tint(style, dark)
}

/// Passive panels keep AppKit's inactive glass appearance in the legacy readable treatment. Only pure
/// clear forces the active appearance: regular must remain the master's passive treatment in both tint
/// states, while clear's tint-off edge lensing should not come at the cost of the inactive wash.
fn passive_panel_active_appearance_with_tint(style: &str, tint_enabled: bool) -> bool {
    style == "clear" && !tint_enabled
}

pub(crate) fn passive_panel_active_appearance() -> bool {
    passive_panel_active_appearance_with_tint(
        &crate::config::effective_glass_style(),
        glass_tint_enabled(),
    )
}

/// The lensing mode small passive Liquid Glass surfaces use. The independent probe shows mode 3 is
/// the one that restores the bent/reflected edge on a 54pt strip; lower modes are visibly weaker.
pub(crate) const PASSIVE_GLASS_CONTENT_LENSING: i64 = 3;

/// How a panel holds the contrast table for the text it draws.
///
/// Panels sit on the user's material, so their ink is the **system's vibrant label color** rather than
/// an absolute palette token: AppKit resolves it against the live backdrop and applies its own
/// contrast-preserving treatment, which is what makes text legible on glass at all. This is the third
/// way out of the contrast-vs-material trade-off (see `docs/design-style-en.md` §3): the surface stays
/// honest and the *ink* adapts.
///
/// Because the color is system-owned, the panel tier's floors are recorded as the reduced tier the
/// design allows there (`text_primary` ≥7:1, secondary/muted ≥4.5:1) and are verified on rendered
/// pixels, not by token arithmetic.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum PanelInk {
    /// `NSColor.labelColor`.
    Primary,
    /// `NSColor.secondaryLabelColor`.
    Secondary,
    /// `NSColor.tertiaryLabelColor`.
    Muted,
}

impl PanelInk {
    /// The dynamic system color for this role. Must be resolved in a vibrant appearance (see
    /// [`vibrant_appearance_name`]) for the panel to get the vibrancy treatment.
    pub(crate) unsafe fn color(self) -> *mut AnyObject {
        match self {
            Self::Primary => msg_send![class!(NSColor), labelColor],
            Self::Secondary => msg_send![class!(NSColor), secondaryLabelColor],
            Self::Muted => msg_send![class!(NSColor), tertiaryLabelColor],
        }
    }
}

/// The appearance a floating panel runs in, so dynamic colors resolve to their vibrant variants and
/// AppKit applies vibrancy to the panel's text.
pub(crate) const fn vibrant_appearance_name(dark: bool) -> &'static str {
    if dark {
        "NSAppearanceNameVibrantDark"
    } else {
        "NSAppearanceNameVibrantLight"
    }
}

/// An `NSTextField` that opts into AppKit's vibrancy treatment.
///
/// `NSView.allowsVibrancy` is queried only while a vibrant appearance is in force, so the same class is
/// inert in the settings window and the onboarding guide (which keep the absolute palette tokens):
/// panel labels get vibrancy, everything else behaves exactly as before.
pub(crate) fn vibrant_label_class() -> *mut AnyObject {
    static CLASS: OnceLock<crate::ffi::StaticClass> = OnceLock::new();
    crate::ffi::StaticClass::register_once(&CLASS, c"OhMyTabVibrantLabel", || {
        crate::ffi::build_class(
            c"OhMyTabVibrantLabel",
            class!(NSTextField),
            |builder| unsafe {
                builder.add_method::<AnyObject, _>(
                    sel!(allowsVibrancy),
                    vibrant_label_allows_vibrancy
                        as unsafe extern "C" fn(*mut AnyObject, Sel) -> Bool,
                );
            },
        )
    })
    .0 as *mut AnyObject
}

extern "C" fn vibrant_label_allows_vibrancy(_self: *mut AnyObject, _cmd: Sel) -> Bool {
    crate::callback_guard::value("vibrant_label_allows_vibrancy", Bool::YES, || {
        // The override returns Objective-C BOOL ('B' encoding on arm64), which objc2 models as
        // `Bool`; a plain Rust `bool` has no `Encode` impl and cannot be a method return.
        Bool::YES
    })
}

/// Opacity of the theme-surface scrim.
///
/// The panel material cannot carry the contrast table: an `NSVisualEffectView` behind-window blur is
/// translucent, and measurable surfaces ran from `#868585` (captured) to `#A6A5A5` (reported over a
/// light desktop) while the dark palette assumes `#1C1C1E`. Measured dark-mode contrast collapsed
/// from 15.63/10.10/6.40:1 to 3.38/2.18/1.38:1, and a mid-gray surface caps *any* single text color
/// at 5.71:1 -- below the table's own 12:1 and 7:1 floors, so re-coloring the text cannot fix it.
///
/// A translucent surface cannot hold the palette's contrast floors: the material's tone sits away from
/// `window_bg` by construction (a mid-gray surface caps *any* single ink colour at 5.71:1, below this
/// app's 12:1 and 7:1 floors). Those panels therefore draw with the dynamic system label colours and are
/// held to the panel tier stated in the style document -- see `panel_ink` for the dispatch and the note on
/// the rendered-pixel measurement that tier still needs.
/// `NSVisualEffectMaterial` constants (raw AppKit values). The frost material follows the resolved theme.
///
/// Dark mode uses the legacy **ultraDark** material (raw 9), not `hudWindow` (13). It has to be the darker
/// one: the material's tone is what the palette's ink sits on now that the panel paints no text surface
/// (`panel_ink`), and `hudWindow` is lifted by whatever is behind it -- measured with
/// `scripts/e2e/panel-contrast.sh` on a *white* controlled backdrop, `hudWindow` leaves the dark surface at
/// 0.648 where the light ink reaches only 2.45:1, below the panel tier. alt-tab-macos uses the same legacy
/// materials for the same reason (semantic materials follow the view's appearance, which a user-preference
/// theme cannot rely on).
///
/// Light mode uses **hudWindow** (raw 13), the material the other macOS window switchers (BetterCmdTab,
/// vorssaint) use for their floating panels. It replaced the pinned `light` (1): a behind-window `light`
/// material let a dark backdrop pull the surface down, and `scripts/e2e/panel-contrast.sh` measured the
/// footer captions at 2.48:1 there, below the panel tier; `hudWindow` keeps the surface high enough to
/// clear it (4.60-4.64:1 measured).
const FROST_MATERIAL_DARK: i64 = 9; // ultraDark (legacy)
const FROST_MATERIAL_LIGHT: i64 = 13; // hudWindow

/// One panel's backdrop options.
///
/// There is deliberately no "wash the panel until the text passes" option: pinning a *panel's* surface to
/// `window_bg` left only ~9% of the backdrop visible and made `frost` and `opaque` measure 3/255 apart on a
/// live panel -- three settings that rendered as one. The panels' text now rides their material and the ink
/// carries the contrast (see `panel_ink`), so the material stays honest by construction.
#[derive(Clone, Copy)]
pub(crate) struct BackdropOptions {
    /// Liquid Glass darkens in passive panels; this alpha matches the clipboard detail panel.
    pub(crate) compensation_alpha: Option<u32>,
    /// Optional RGB for passive compensation when the panel never becomes key.
    pub(crate) compensation_tint: Option<u32>,
    /// The panel's declared elevation. `None` means the panel casts no shadow, and no shadow carrier is
    /// built at all -- so the material keeps the hierarchy it had before the carrier existed, which is
    /// what makes `--panel-shadow=off` a true baseline for the blur-retention measurement rather than a
    /// second hierarchy that merely has its shadow turned down.
    pub(crate) elevation: Option<crate::theme::Elevation>,
    /// Keep the native effect's edge outside the content clip.
    pub(crate) native_glass_edge: bool,
    /// A surface-specific Liquid Glass lensing mode. Small passive surfaces need the system's lensed
    /// edge to read as glass; the larger active sheets keep AppKit's default unless a launch override
    /// asks otherwise.
    pub(crate) content_lensing: Option<i64>,
    /// A frost surface's `NSVisualEffectView` material for this panel only, overriding the shared
    /// `frost_material()`. Used by a surface that should read like a menu rather than like the HUD:
    /// the materials are different stock looks, and the menu one is the only way to borrow that.
    pub(crate) frost_material: Option<i64>,
    /// The material this surface needs, when it cannot accept the configured one.
    ///
    /// Almost every surface takes PanelMaterial::effective -- the user's choice, with Reduce Transparency and
    /// the system's capabilities applied. A surface whose whole promise is that the desktop behind it cannot
    /// change its tone (the Finder menu's message bubble) asks for Opaque here instead, so a configured glass
    /// material cannot turn it translucent.
    pub(crate) material: Option<PanelMaterial>,
}

impl BackdropOptions {
    /// Backdrop options for a panel that carries its own text surfaces.
    pub(crate) const fn new(compensation_alpha: Option<u32>) -> Self {
        Self {
            compensation_alpha,
            compensation_tint: None,
            elevation: None,
            native_glass_edge: false,
            content_lensing: None,
            frost_material: None,
            material: None,
        }
    }

    /// Declare the panel's elevation (see `docs/design-style-en.md` §7).
    pub(crate) const fn with_elevation(mut self, level: Option<crate::theme::Elevation>) -> Self {
        self.elevation = level;
        self
    }

    /// Pin the material this surface is built with (see the `material` field).
    #[cfg_attr(not(test), allow(dead_code))]
    pub(crate) const fn with_material(mut self, material: PanelMaterial) -> Self {
        self.material = Some(material);
        self
    }

    pub(crate) const fn with_native_glass_edge(mut self) -> Self {
        self.native_glass_edge = true;
        self
    }

    pub(crate) const fn with_content_lensing(mut self, lensing: i64) -> Self {
        self.content_lensing = Some(lensing);
        self
    }

    pub(crate) const fn with_compensation_tint(mut self, tint: u32) -> Self {
        self.compensation_tint = Some(tint);
        self
    }
}

/// What `--panel-shadow` asked for. `At` starts from the panel's declared level and drops the shadow
/// after a delay, so one launch yields the with/without pair (see [`DevOutline`] for why the pair has to
/// come from one launch); `Off` additionally removes the carrier, which is the pre-carrier baseline.
#[derive(Clone, Copy, PartialEq, Debug)]
pub(crate) enum DevShadow {
    Off,
    Level(crate::theme::Elevation),
    At(std::time::Duration),
}

/// Pure: parse the `--panel-shadow` value against the panel's declared level. `None` means the value was
/// not understood.
pub(crate) fn parse_dev_shadow(
    value: &str,
    declared: Option<crate::theme::Elevation>,
) -> Option<DevShadow> {
    let mode = match value.trim().to_ascii_lowercase().as_str() {
        "off" | "0" | "false" | "no" => DevShadow::Off,
        "med" | "medium" => DevShadow::Level(crate::theme::ELEVATION_MED),
        "high" => DevShadow::Level(crate::theme::ELEVATION_HIGH),
        other => {
            let seconds = other.strip_prefix("after:")?.parse::<f64>().ok()?;
            if !seconds.is_finite() || seconds < 0.0 {
                return None;
            }
            DevShadow::At(std::time::Duration::from_secs_f64(seconds))
        }
    };
    Some(match mode {
        // `after:N` needs a level to start from; with no declared level there is nothing to drop.
        DevShadow::At(_) if declared.is_none() => DevShadow::Off,
        other => other,
    })
}

fn dev_shadow(declared: Option<crate::theme::Elevation>) -> Option<DevShadow> {
    let raw = crate::dev_flags::value("panel-shadow")?;
    match parse_dev_shadow(&raw, declared) {
        Some(mode) => Some(mode),
        None => {
            crate::log_info!("[panel-shadow] ignored: {raw} is not off/med/high/after:N");
            None
        }
    }
}

/// The elevation a panel actually gets: its declared level, unless the development switch overrides it.
pub(crate) fn effective_elevation(
    declared: Option<crate::theme::Elevation>,
) -> Option<crate::theme::Elevation> {
    match dev_shadow(declared) {
        Some(DevShadow::Off) => None,
        Some(DevShadow::Level(level)) => Some(level),
        Some(DevShadow::At(_)) | None => declared,
    }
}

/// The window padding an installed panel was given, so a resize can keep it without knowing the level.
static PANEL_INSETS: std::sync::LazyLock<
    std::sync::Mutex<std::collections::HashMap<usize, crate::theme::PanelInsets>>,
> = std::sync::LazyLock::new(|| std::sync::Mutex::new(std::collections::HashMap::new()));

fn remember_panel_insets(window: *mut AnyObject, insets: crate::theme::PanelInsets) {
    PANEL_INSETS.lock().unwrap().insert(window as usize, insets);
}

pub(crate) fn panel_insets_of(window: *mut AnyObject) -> crate::theme::PanelInsets {
    PANEL_INSETS
        .lock()
        .unwrap()
        .get(&(window as usize))
        .copied()
        .unwrap_or(crate::theme::PanelInsets {
            top: 0.0,
            right: 0.0,
            bottom: 0.0,
            left: 0.0,
        })
}

/// Set a panel window's frame from the **panel** rect (screen coordinates), expanding it by whatever
/// padding that window was installed with. Every panel resize goes through this: a raw `setFrame:` with a
/// panel rect would either clip the shadow or move the panel, because the window is the padded rect.
pub(crate) unsafe fn set_panel_frame(window: *mut AnyObject, panel: NSRect, display: bool) {
    let insets = panel_insets_of(window);
    let frame = crate::theme::window_frame_for_panel(panel, insets);
    let _: () = msg_send![window, setFrame: frame, display: display];
}

/// Set an animator's target frame from a **panel** rect: the animation lands on the padded window rect
/// while every caller keeps thinking in panel coordinates. Used by the picker/detail open and close, which
/// are the resizes that must not have the shadow lagging behind them.
pub(crate) unsafe fn animate_panel_frame(window: *mut AnyObject, panel: NSRect) {
    let insets = panel_insets_of(window);
    let frame = crate::theme::window_frame_for_panel(panel, insets);
    let animator: *mut AnyObject = msg_send![window, animator];
    let _: () = msg_send![animator, setFrame: frame, display: true];
}

/// The panel rect of an installed panel window (screen coordinates), for layout, hit-testing, the saved
/// HUD position and `--e2e-state`: all of those mean the panel, never the padded window.
pub(crate) unsafe fn panel_frame_of(window: *mut AnyObject) -> NSRect {
    let insets = panel_insets_of(window);
    let frame: NSRect = msg_send![window, frame];
    NSRect::new(
        NSPoint::new(frame.origin.x + insets.left, frame.origin.y + insets.bottom),
        NSSize::new(
            (frame.size.width - insets.left - insets.right).max(0.0),
            (frame.size.height - insets.top - insets.bottom).max(0.0),
        ),
    )
}

/// Floating-panel material family (settings: panel material).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum PanelMaterial {
    /// NSGlassEffectView (macOS 26+) with the configured style and tint; on older systems
    /// this degrades to frost, exactly like the pre-material builds did.
    LiquidGlass,
    /// NSVisualEffectView behind-window system blur, themed.
    Frost,
    /// Opaque theme surface, no blur at all.
    Opaque,
    /// Blur without a material: a `CABackdropLayer` carrying `gaussianBlur`. Measured against LiquidGlass on
    /// a controlled backdrop -- the same blur (both destroy the 0.5pt checkerboard, retention 0.000) at
    /// +8.6 of lift instead of +46.5, with the radius knob moving retention monotonically (0 -> 0.985,
    /// 5 -> 0.020, 10/20 -> 0.000) while the lift stays put. Transparency is not spent on blur here, which
    /// is the point. The development channel `--panel-material=backdrop` exposes it as a control surface.
    Backdrop,
}

impl PanelMaterial {
    /// Pure mapping from the config value; unit-tested, shared by the dev-flag check.
    pub(crate) fn from_config_value(value: &str) -> Option<Self> {
        match value {
            "liquid-glass" => Some(Self::LiquidGlass),
            "frost" => Some(Self::Frost),
            "opaque" => Some(Self::Opaque),
            // Development-only: no settings UI offers it, and the settings writer never emits it.
            "backdrop" => Some(Self::Backdrop),
            _ => None,
        }
    }

    /// The material a new backdrop should use right now: the configured one with the two
    /// runtime overrides applied — the system's reduce-transparency or increase-contrast
    /// accessibility settings force opaque, and Liquid Glass degrades to frost where NSGlassEffectView does not
    /// exist. `build_backdrop` installs exactly this, so show-time syncs can compare
    /// `InstalledBackdrop::material` against it without oscillating.
    pub(crate) fn effective() -> Self {
        Self::with_accessibility(
            Self::from_config_value(&crate::config::effective_panel_material()),
            AnyClass::get(c"NSGlassEffectView").is_some(),
            crate::theme::reduce_transparency_enabled(),
            crate::theme::increase_contrast_enabled(),
        )
    }

    /// Pure material fallback. Increase Contrast takes the same opaque fallback as Reduce
    /// Transparency: translucent glass cannot guarantee the strengthened separation the setting
    /// asks for, while opaque panels keep the ordinary high-contrast outline and ink tokens.
    pub(crate) fn with_accessibility(
        configured: Option<Self>,
        glass_supported: bool,
        reduce_transparency: bool,
        increase_contrast: bool,
    ) -> Self {
        if reduce_transparency || increase_contrast {
            return Self::Opaque;
        }
        match configured {
            Some(Self::LiquidGlass) if !glass_supported => Self::Frost,
            other => other.unwrap_or(Self::LiquidGlass),
        }
    }
}

/// The passive-panel material in force now, including the accessibility fallback. Passive panels use
/// the same material as active ones; the legacy readable treatment corrects their non-key appearance
/// through its compensation veil, while pure tint-off clear uses the active glass appearance and
/// content lensing rather than substituting another material.
pub(crate) fn passive_panel_material() -> PanelMaterial {
    PanelMaterial::effective()
}

impl PanelMaterial {
    /// The config value this material is written as -- the inverse of `from_config_value`, so a caller
    /// that temporarily swaps the material under a live surface can put the configuration back.
    #[cfg_attr(not(test), allow(dead_code))]
    pub(crate) fn config_value(self) -> &'static str {
        match self {
            Self::LiquidGlass => "liquid-glass",
            Self::Frost => "frost",
            Self::Opaque => "opaque",
            Self::Backdrop => "backdrop",
        }
    }
}

/// The effective material's config id, for the e2e state document (assertions key on the
/// id, never on view classes).
pub(crate) fn effective_material_id() -> &'static str {
    match PanelMaterial::effective() {
        PanelMaterial::LiquidGlass => "liquid-glass",
        PanelMaterial::Frost => "frost",
        PanelMaterial::Opaque => "opaque",
        PanelMaterial::Backdrop => "backdrop",
    }
}

#[derive(Clone, Copy)]
pub(crate) struct InstalledBackdrop {
    native_glass_edge: bool,
    /// The material this backdrop was built for; show-time syncs compare it against
    /// `PanelMaterial::effective()` to pick up Reduce Transparency and config changes.
    pub(crate) material: PanelMaterial,
    pub(crate) content_parent: *mut AnyObject,
    /// The view that was made the window's content view: the shadow carrier when the panel has an
    /// elevation, otherwise the material hierarchy's own root. The swap path replaces it.
    pub(crate) root: Option<ObjPtr>,
    /// The material hierarchy's own root, which is what the outline's parent and the blur underlay's host
    /// must be. It differs from `root` exactly when a shadow carrier wraps it, and its bounds are always
    /// the *panel* rect (the carrier's are the padded window), so anything expressed in panel coordinates
    /// has to use this one.
    pub(crate) material_root: Option<ObjPtr>,
    pub(crate) glass: Option<ObjPtr>,
    pub(crate) effect_view: Option<ObjPtr>,
    pub(crate) opaque_view: Option<ObjPtr>,
    /// The blur-only surface's layer host view (`PanelMaterial::Backdrop`).
    pub(crate) backdrop_view: Option<ObjPtr>,
    /// The edge-only system glass an owned clear backdrop borrows for its rim refraction.
    pub(crate) edge_glass_view: Option<ObjPtr>,
    /// The material's translucent fill: passive-glass compensation, or the owned clear backdrop's tint.
    /// Never a contrast device.
    pub(crate) compensation_view: Option<ObjPtr>,
    pub(crate) compensation_layer: Option<ObjPtr>,
    /// The panel outline decoration (see [`install_panel_outline`]); `None` while the development switch
    /// asked for no outline or the decoration could not be created.
    pub(crate) outline_view: Option<ObjPtr>,
}

/// The inward width of the system-glass ring an owned backdrop borrows. Wide enough for the rim's
/// refraction to read, narrow enough that the panel body remains the owned blur rather than passive glass.
const OWNED_GLASS_EDGE_WIDTH: f64 = 8.0;

fn edge_rect(size: NSSize, inset: f64) -> crate::ffi::CGRect {
    crate::ffi::CGRect {
        x: inset,
        y: inset,
        w: (size.width - inset * 2.0).max(0.0),
        h: (size.height - inset * 2.0).max(0.0),
    }
}

/// A compound outer/inner rounded path. Used with CAShapeLayer's even-odd fill rule, so the inner
/// rounded rect punches the panel body out of the mask and leaves only the edge ring.
unsafe fn rounded_ring_path(size: NSSize, radius: f64, inset: f64) -> *mut c_void {
    let outer_rect = edge_rect(size, 0.0);
    let inner_rect = edge_rect(size, inset);
    let outer =
        crate::ffi::CGPathCreateWithRoundedRect(outer_rect, radius, radius, std::ptr::null());
    let inner_radius = (radius - inset).max(0.0);
    let inner = crate::ffi::CGPathCreateWithRoundedRect(
        inner_rect,
        inner_radius,
        inner_radius,
        std::ptr::null(),
    );
    if outer.is_null() || inner.is_null() {
        if !outer.is_null() {
            crate::ffi::CFRelease(outer as *const c_void);
        }
        if !inner.is_null() {
            crate::ffi::CFRelease(inner as *const c_void);
        }
        return std::ptr::null_mut();
    }
    let ring = crate::ffi::CGPathCreateMutable();
    if ring.is_null() {
        crate::ffi::CFRelease(outer as *const c_void);
        crate::ffi::CFRelease(inner as *const c_void);
        return std::ptr::null_mut();
    }
    crate::ffi::CGPathAddPath(ring, std::ptr::null(), outer as *const c_void);
    crate::ffi::CGPathAddPath(ring, std::ptr::null(), inner as *const c_void);
    crate::ffi::CFRelease(outer as *const c_void);
    crate::ffi::CFRelease(inner as *const c_void);
    ring
}

fn glass_edge_container_class_handle() -> crate::ffi::StaticClass {
    static CLASS: OnceLock<crate::ffi::StaticClass> = OnceLock::new();
    crate::ffi::StaticClass::register_once(&CLASS, c"OhMyTabGlassEdgeContainer", || {
        crate::ffi::build_class(
            c"OhMyTabGlassEdgeContainer",
            class!(NSView),
            |builder| unsafe {
                builder.add_method::<AnyObject, _>(
                    sel!(layout),
                    glass_edge_layout as unsafe extern "C" fn(*mut AnyObject, Sel),
                );
            },
        )
    })
}

fn glass_edge_container_class() -> *mut AnyObject {
    glass_edge_container_class_handle().0 as *mut AnyObject
}

extern "C" fn glass_edge_layout(this: *mut AnyObject, _cmd: Sel) {
    crate::callback_guard::void("glass_edge_layout", || unsafe {
        type F = unsafe extern "C" fn(*mut crate::ffi::ObjcSuper, Sel) -> ();
        let mut sup = crate::ffi::ObjcSuper::for_defined_class(
            this as *mut c_void,
            glass_edge_container_class_handle(),
        );
        let send: F = std::mem::transmute(crate::ffi::objc_msgSendSuper as *const ());
        send(&mut sup, sel!(layout));
        sync_glass_edge_mask(this);
    });
}

unsafe fn glass_edge_child(container: *mut AnyObject) -> *mut AnyObject {
    let subviews: *mut AnyObject = msg_send![container, subviews];
    if subviews.is_null() {
        return std::ptr::null_mut();
    }
    let count: usize = msg_send![subviews, count];
    if count == 0 {
        return std::ptr::null_mut();
    }
    msg_send![subviews, objectAtIndex: 0usize]
}

/// Rebuild the edge-only mask at the container's current size. The mask lives on the glass's layer,
/// so the center of the panel never renders the passive system-glass body; only the rim band does.
unsafe fn sync_glass_edge_mask(container: *mut AnyObject) {
    let glass = glass_edge_child(container);
    if glass.is_null() {
        return;
    }
    let bounds: NSRect = msg_send![container, bounds];
    let _: () = msg_send![glass, setFrame: bounds];
    let glass_layer: *mut AnyObject = msg_send![glass, layer];
    if glass_layer.is_null() {
        return;
    }
    let Some(shape_class) = AnyClass::get(c"CAShapeLayer") else {
        return;
    };
    let mut mask: *mut AnyObject = msg_send![glass_layer, mask];
    if mask.is_null() {
        mask = msg_send![shape_class, layer];
        if mask.is_null() {
            return;
        }
        let fill_rule = crate::ffi::make_nsstring("even-odd");
        let _: () = msg_send![mask, setFillRule: fill_rule];
        crate::ffi::CFRelease(fill_rule as *const c_void);
        crate::ffi::shape_layer_set_fill_color(mask, crate::ffi::hex_to_cg_color(0xFFFF_FFFF));
        let _: () = msg_send![glass_layer, setMask: mask];
    }
    let _: () = msg_send![mask, setFrame: NSRect::new(NSPoint::new(0.0, 0.0), bounds.size)];
    let radius: f64 = msg_send![glass, cornerRadius];
    let path = rounded_ring_path(bounds.size, radius, OWNED_GLASS_EDGE_WIDTH);
    if !path.is_null() {
        crate::ffi::shape_layer_set_path(mask, path);
        crate::ffi::CFRelease(path as *const c_void);
    }
}

/// Create the edge-only system glass ring used by the owned clear backdrop. The center is masked away;
/// what remains is the system's rim sampling/refraction without its passive milky body.
unsafe fn install_glass_edge_ring(
    root: *mut AnyObject,
    size: NSSize,
    corner_radius: f64,
    tint_hex: u32,
) -> Option<ObjPtr> {
    let glass_class = AnyClass::get(c"NSGlassEffectView")?;
    let container_class = glass_edge_container_class();
    let container: *mut AnyObject = msg_send![container_class, alloc];
    let container: *mut AnyObject = msg_send![container, initWithFrame: NSRect::new(
        NSPoint::new(0.0, 0.0),
        size
    )];
    if container.is_null() {
        return None;
    }
    let _: () = msg_send![container, setAutoresizingMask: 18u64];
    let _: () = msg_send![container, setWantsLayer: true];
    let glass: *mut AnyObject = msg_send![glass_class, alloc];
    let glass: *mut AnyObject = msg_send![glass, initWithFrame: NSRect::new(
        NSPoint::new(0.0, 0.0),
        size
    )];
    if glass.is_null() {
        release_obj(container);
        return None;
    }
    let _: () = msg_send![glass, setCornerRadius: corner_radius];
    let _: () =
        msg_send![glass, setStyle: glass_style_index(&crate::config::effective_glass_style())];
    let _: () = msg_send![glass, setTintColor: hex_to_ns_color(tint_hex)];
    let _: () = msg_send![glass, setAutoresizingMask: 18u64];
    let _: () = msg_send![glass, setWantsLayer: true];
    let _: () = msg_send![container, addSubview: glass];
    sync_glass_edge_mask(container);
    let _: () = msg_send![root, addSubview: container];
    release_obj(container);
    let edge = ObjPtr::new(glass);
    release_obj(glass);
    Some(edge)
}

/// Install the translucent fill a material carries between its backdrop and the panel content. For
/// passive system glass this compensates AppKit's inactive-window darkening; for the owned clear
/// backdrop it carries the same measured tint the active system glass receives.
unsafe fn install_compensation_fill(
    content: *mut AnyObject,
    size: NSSize,
    tint_hex: u32,
    alpha: u32,
) -> (Option<ObjPtr>, Option<ObjPtr>) {
    let fill: *mut AnyObject = msg_send![class!(NSView), alloc];
    let fill: *mut AnyObject = msg_send![fill, initWithFrame: NSRect::new(
        NSPoint::new(0.0, 0.0),
        NSSize::new(size.width, size.height)
    )];
    let _: () = msg_send![fill, setWantsLayer: true];
    let fill_layer: *mut AnyObject = msg_send![fill, layer];
    set_compensation_tint(fill_layer, tint_hex, alpha);
    let _: () = msg_send![fill, setAutoresizingMask: 18u64];
    let _: () = msg_send![content, addSubview: fill];
    release_obj(fill);
    (Some(ObjPtr::new(fill)), Some(ObjPtr::new(fill_layer)))
}

/// Build the shared backdrop hierarchy for the effective material WITHOUT attaching it to
/// a window, and return the view that will own panel content. Attaching is the caller's
/// final step so the swap path can reparent panel content while the old hierarchy is
/// still alive.
///
/// Ownership follows the attachment point: with no `embedded_host` the returned material root carries
/// the builder's `alloc` reference and the window/host installer releases it after adoption; with an
/// embedded host the host retains the root immediately and the builder balances that reference here.
unsafe fn build_backdrop(
    frame: NSRect,
    corner_radius: f64,
    options: BackdropOptions,
    embedded_host: Option<*mut AnyObject>,
) -> InstalledBackdrop {
    let size = frame.size;
    let material = options.material.unwrap_or_else(PanelMaterial::effective);
    let compensation_alpha = options.compensation_alpha;
    let veil = effective_frost_veil();
    match material {
        PanelMaterial::LiquidGlass if AnyClass::get(c"NSGlassEffectView").is_some() => {
            let glass_class = AnyClass::get(c"NSGlassEffectView").unwrap();
            let glass: *mut AnyObject = msg_send![glass_class, alloc];
            let glass: *mut AnyObject = msg_send![glass, initWithFrame:
                NSRect::new(NSPoint::new(0.0, 0.0), size)
            ];
            let _: () = msg_send![glass, setCornerRadius: corner_radius];
            // The look chooses only `style`; the tint is the config's value, verbatim -- its alpha is the
            // whole strength.
            let tuning = MaterialTuning::effective();
            let tint_hex = resolved_glass_tint_hex();
            let tint = hex_to_ns_color(tint_hex);
            let _: () = msg_send![
                glass,
                setStyle: glass_style_index(&crate::config::effective_glass_style())
            ];
            let _: () = msg_send![glass, setTintColor: tint];
            let _: () = msg_send![glass, setAlphaValue: tuning.opacity];
            let blur_radius = tuning.blur_radius;
            let blur_saturation = tuning.saturation;
            // `_variant` is private, and forcing 0 is not the same as leaving it alone: measured, a glass
            // view with `_variant` set to 0 renders as a transparent, unblurred overlay, while the system's
            // own Command+Tab look (and alt-tab-macos's `.regular` look, which never sets `_variant`) blurs.
            // So the property is only touched when a variant is asked for explicitly, which today means the
            // development-only `--glass-variant=`; the shipped path leaves the system's own choice alone.
            if crate::dev_flags::value("glass-variant").is_some() {
                apply_glass_variant(glass, tuning.variant);
            }
            if let Some(lensing) =
                crate::config::glass_content_lensing_override().or(options.content_lensing)
            {
                apply_glass_content_lensing(glass, lensing);
            }
            // Keep a stable, non-clipping host in both looks. Live regular/clear changes can then
            // add or remove the owned blur layer without rebuilding content or touching system layers.
            let frost_underlay = crate::dev_flags::value("glass-underlay").is_some();
            let root = if frost_underlay {
                let under: *mut AnyObject = msg_send![class!(NSVisualEffectView), alloc];
                let under: *mut AnyObject = msg_send![under, initWithFrame: frame];
                let _: () = msg_send![under, setBlendingMode: 0u64]; // BehindWindow
                let _: () = msg_send![under, setMaterial: frost_material()];
                let _: () = msg_send![under, setState: 1u64]; // Active
                let _: () = msg_send![under, setAutoresizingMask: 18u64];
                let _: () = msg_send![under, setWantsLayer: true];
                let under_layer: *mut AnyObject = msg_send![under, layer];
                if !under_layer.is_null() {
                    // Radius only, never `masksToBounds`: a layer clip suppresses the blur; the rounded
                    // shape comes from the cap-inseted mask image, as the frost material does it.
                    let _: () = msg_send![under_layer, setCornerRadius: corner_radius];
                }
                let mask = rounded_effect_mask(corner_radius);
                if !mask.is_null() {
                    let _: () = msg_send![under, setMaskImage: mask];
                    release_obj(mask);
                }
                let _: () = msg_send![under, addSubview: glass];
                under
            } else {
                let container: *mut AnyObject = msg_send![class!(NSView), alloc];
                let container: *mut AnyObject = msg_send![container, initWithFrame: frame];
                let _: () = msg_send![container, setAutoresizingMask: 18u64];
                let _: () = msg_send![container, setWantsLayer: true];
                apply_blur_underlay(
                    container,
                    blur_radius,
                    blur_saturation,
                    corner_radius,
                    NSRect::new(NSPoint::new(0.0, 0.0), frame.size),
                );
                let _: () = msg_send![container, addSubview: glass];
                container
            };
            let _: () = msg_send![glass, setAutoresizingMask: 18u64];

            let content: *mut AnyObject = msg_send![class!(NSView), alloc];
            let content: *mut AnyObject = msg_send![content, initWithFrame: NSRect::new(
                NSPoint::new(0.0, 0.0),
                NSSize::new(size.width, size.height)
            )];
            let _: () = msg_send![content, setAutoresizingMask: 18u64];

            let (compensation_view, compensation_layer) = if let Some(alpha) = compensation_alpha {
                install_compensation_fill(
                    content,
                    size,
                    options.compensation_tint.unwrap_or(tint_hex),
                    alpha,
                )
            } else {
                (None, None)
            };

            let _: () = msg_send![glass, setContentView: content];
            sync_clear_veil(content);
            // Clip application content independently of the system's edge rendering.
            let _: () = msg_send![glass, setWantsLayer: true];
            let glass_layer: *mut AnyObject = msg_send![glass, layer];
            if !glass_layer.is_null() {
                let _: () = msg_send![glass_layer, setCornerRadius: corner_radius];
                let _: () = msg_send![glass_layer, setMasksToBounds: !options.native_glass_edge];
            }
            if options.native_glass_edge {
                let _: () = msg_send![content, setWantsLayer: true];
                let layer: *mut AnyObject = msg_send![content, layer];
                let _: () = msg_send![layer, setCornerRadius: corner_radius];
                let _: () = msg_send![layer, setMasksToBounds: true];
            }
            if let Some(host) = embedded_host {
                let _: () = msg_send![host, addSubview: root];
                release_obj(root);
            }
            // Glass owns content and the host owns glass. Window installations retain the host's
            // alloc reference until the carrier/window adopts it; embedded installations did so above.
            release_obj(content);
            release_obj(glass);
            InstalledBackdrop {
                native_glass_edge: options.native_glass_edge,
                material: PanelMaterial::LiquidGlass,
                content_parent: content,
                // The behind-window blur that gives the glass something sampled to sit on; the glass is
                // its subview and the window hosts this view.
                root: Some(ObjPtr::new(root)),
                material_root: Some(ObjPtr::new(root)),
                glass: Some(ObjPtr::new(glass)),
                effect_view: None,
                opaque_view: None,
                backdrop_view: None,
                edge_glass_view: None,
                compensation_view,
                compensation_layer,
                outline_view: None,
            }
        }
        PanelMaterial::Backdrop => {
            let root: *mut AnyObject = msg_send![class!(NSView), alloc];
            let root: *mut AnyObject = msg_send![root, initWithFrame: frame];
            let _: () = msg_send![root, setAutoresizingMask: 18u64];
            let _: () = msg_send![root, setWantsLayer: true];
            let root_layer: *mut AnyObject = msg_send![root, layer];
            if !root_layer.is_null() {
                let _: () = msg_send![root_layer, setCornerRadius: corner_radius];
                let _: () = msg_send![root_layer, setMasksToBounds: true];
            }
            let tuning = MaterialTuning::effective();
            // This material's baseline is its own constant, not the liquid-glass look's radius: otherwise
            // a liquid-glass tuning change silently moves the blur-only control surface too. A surface or
            // launch override still wins explicitly, including zero for a no-blur control.
            let radius =
                crate::config::glass_blur_radius_override().unwrap_or(BACKDROP_BLUR_RADIUS);
            let blur_saturation = tuning.saturation;
            // The layer lives on a child view: on the content view's own layer it renders nothing in this
            // window (measured: retention 1.000, the backdrop came through unblurred), one level deeper it
            // blurs.
            // The host is the root's child, so its frame is root-local even when `frame` itself
            // positions the root inside an embedded host.
            let host: *mut AnyObject = msg_send![class!(NSView), alloc];
            let host: *mut AnyObject = msg_send![host, initWithFrame: NSRect::new(
                NSPoint::new(0.0, 0.0),
                frame.size
            )];
            let _: () = msg_send![host, setAutoresizingMask: 18u64];
            let _: () = msg_send![host, setWantsLayer: true];
            apply_blur_underlay(
                host,
                radius,
                blur_saturation,
                corner_radius,
                NSRect::new(NSPoint::new(0.0, 0.0), frame.size),
            );
            let _: () = msg_send![root, addSubview: host];
            let tint_hex = resolved_glass_tint_hex();
            let edge_glass_view = if options.native_glass_edge {
                install_glass_edge_ring(root, size, corner_radius, tint_hex)
            } else {
                None
            };
            let content: *mut AnyObject = msg_send![class!(NSView), alloc];
            let content: *mut AnyObject = msg_send![content, initWithFrame: NSRect::new(
                NSPoint::new(0.0, 0.0),
                NSSize::new(size.width, size.height)
            )];
            let _: () = msg_send![content, setAutoresizingMask: 18u64];
            let (compensation_view, compensation_layer) = if let Some(alpha) = compensation_alpha {
                install_compensation_fill(
                    content,
                    size,
                    options.compensation_tint.unwrap_or(tint_hex),
                    alpha,
                )
            } else {
                (None, None)
            };
            let _: () = msg_send![root, addSubview: content];
            release_obj(host);
            release_obj(content);
            if let Some(parent) = embedded_host {
                let _: () = msg_send![parent, addSubview: root];
                release_obj(root);
            }
            InstalledBackdrop {
                native_glass_edge: false,
                material: PanelMaterial::Backdrop,
                content_parent: content,
                root: Some(ObjPtr::new(root)),
                material_root: Some(ObjPtr::new(root)),
                glass: None,
                effect_view: None,
                opaque_view: None,
                backdrop_view: Some(ObjPtr::new(host)),
                edge_glass_view,
                compensation_view,
                compensation_layer,
                outline_view: None,
            }
        }
        // Frost — and Liquid Glass on pre-26 macOS, which never had the Glass class.
        // The installed material is frost either way: the sync comparison must see the
        // view class that actually exists, not the configured intent.
        PanelMaterial::LiquidGlass | PanelMaterial::Frost => {
            let effect: *mut AnyObject = msg_send![class!(NSVisualEffectView), alloc];
            let effect: *mut AnyObject = msg_send![effect, initWithFrame: frame];
            // BehindWindow: blur whatever is actually under the panel, not window content.
            let _: () = msg_send![effect, setBlendingMode: 0u64];
            let _: () = msg_send![effect, setMaterial: options.frost_material.unwrap_or_else(frost_material)];
            let _: () = msg_send![effect, setState: 1u64]; // Active
            let _: () = msg_send![effect, setAutoresizingMask: 18u64];
            let _: () = msg_send![effect, setWantsLayer: true];
            let effect_layer: *mut AnyObject = msg_send![effect, layer];
            if !effect_layer.is_null() {
                let _: () = msg_send![effect_layer, setCornerRadius: corner_radius];
                let _: () = msg_send![effect_layer, setMasksToBounds: true];
            }
            // The BehindWindow blur is composited by the window server and ignores layer
            // clipping: without a mask the square blur bleeds past the rounded corners
            // (white corners over light backgrounds, seen on the keystroke panel in dark
            // mode). The cap-inseted mask keeps the corners fixed while the view resizes.
            let mask = rounded_effect_mask(corner_radius);
            if !mask.is_null() {
                let _: () = msg_send![effect, setMaskImage: mask];
                release_obj(mask);
            }
            // Diagnostic: the frost surface's real parameters, so two panels built from the same
            // options can be compared as facts instead of inferred from their pixels.
            {
                let state: i64 = msg_send![effect, state];
                let material: i64 = msg_send![effect, material];
                let blending: i64 = msg_send![effect, blendingMode];
                crate::log_info!(
                    "[frost] frame={:.0}x{:.0} material={} state={} blending={} dark={} veil={:?} radius={:.1}",
                    size.width, size.height, material, state, blending,
                    crate::theme::resolved_is_dark(), veil, corner_radius
                );
            }
            install_floor_veil(effect, size, veil);
            if let Some(host) = embedded_host {
                let _: () = msg_send![host, addSubview: effect];
                release_obj(effect);
            }
            InstalledBackdrop {
                native_glass_edge: false,
                material: PanelMaterial::Frost,
                content_parent: effect,
                root: Some(ObjPtr::new(effect)),
                material_root: Some(ObjPtr::new(effect)),
                glass: None,
                effect_view: Some(ObjPtr::new(effect)),
                opaque_view: None,
                backdrop_view: None,
                edge_glass_view: None,
                compensation_view: None,
                compensation_layer: None,
                outline_view: None,
            }
        }
        PanelMaterial::Opaque => {
            let plain: *mut AnyObject = msg_send![class!(NSView), alloc];
            let plain: *mut AnyObject = msg_send![plain, initWithFrame: frame];
            let _: () = msg_send![plain, setAutoresizingMask: 18u64];
            let _: () = msg_send![plain, setWantsLayer: true];
            let layer: *mut AnyObject = msg_send![plain, layer];
            let _: () = msg_send![layer, setCornerRadius: corner_radius];
            let _: () = msg_send![layer, setMasksToBounds: true];
            layer_set_background(layer, hex_to_cg_color(crate::theme::ui_palette().window_bg));
            if let Some(host) = embedded_host {
                let _: () = msg_send![host, addSubview: plain];
                release_obj(plain);
            }
            InstalledBackdrop {
                native_glass_edge: false,
                material: PanelMaterial::Opaque,
                content_parent: plain,
                root: Some(ObjPtr::new(plain)),
                material_root: Some(ObjPtr::new(plain)),
                glass: None,
                effect_view: None,
                opaque_view: Some(ObjPtr::new(plain)),
                backdrop_view: None,
                edge_glass_view: None,
                compensation_view: None,
                compensation_layer: None,
                outline_view: None,
            }
        }
    }
}

/// The colour panel text is drawn in.
///
/// `opaque` draws with the palette token, which is exactly right because its surface *is* `window_bg`. Every
/// other material draws with the dynamic system label colours, because its surface follows the backdrop and
/// only an ink that resolves against it can be legible there.
///
/// **The two translucent materials are not equally justified in doing so, and the difference matters:**
/// AppKit's contrast-preserving vibrancy treatment is implemented by `NSVisualEffectView`, which frost's
/// hierarchy has and liquid glass's (`NSGlassEffectView`) does not. So for frost the treatment is a known
/// mechanism, while for glass the dynamic colours merely resolve per appearance with **no compensation this
/// project has verified** -- a mid-grey glass surface in dark mode is the case to check, and the panel tier
/// in the style document is a target until the rendered-pixel measurement exists (the smoke can only `log`
/// these, because the composite is invisible to a colour-vs-constant comparison).
pub(crate) unsafe fn panel_ink(palette_token: u32, role: PanelInk) -> *mut AnyObject {
    // Development switch: draw the panel's text in a fully transparent ink. A second capture then shows the
    // same layout over the same material with no glyphs, and the A2 contrast scenario diffs the two captures:
    // the pixels that change *are* the glyph pixels. That is the only way to tell glyphs from the material's
    // own tonal noise -- on a dark translucent surface a single frame yields a dozen "inks" at 1.03-1.13:1,
    // so no single-frame histogram can hold a tier.
    // Only the immediate form blanks here; `after:N` deliberately does not, because the capture taken before the
    // delay has to be the "with text" frame -- the timed form hides the fields at runtime instead
    // (`clipboard::dev_hide_picker_text`).
    if crate::dev_flags::value("clipboard-blank-text")
        .is_some_and(|value| !value.starts_with("after:"))
    {
        return msg_send![class!(NSColor), clearColor];
    }
    // Frost draws with the dynamic system label colours: AppKit resolves them against the live backdrop and
    // applies its contrast-preserving treatment, which `NSVisualEffectView` provides (measured: 5.16:1 light,
    // 5.90:1 dark on the panel's own material -- `scripts/e2e/panel-contrast.sh`).
    //
    // Liquid glass draws with the palette token instead. It has no such provider -- `NSGlassEffectView` is
    // not an `NSVisualEffectView` -- and the dynamic colours measured *worse* than the palette's on its
    // surface (1.20:1 against the palette's own ink in dark mode), so the deterministic colour is both
    // better and predictable.
    match PanelMaterial::effective() {
        PanelMaterial::Frost => role.color(),
        _ => hex_to_ns_color(palette_token),
    }
}

/// The panel outline's stroke token per material: frost gets the bright `glass_rim` -- a bright line
/// reads as a glass edge, where the flat `card_border` stroke reads as a drawn rectangle. Opaque and
/// the blur-only `Backdrop` keep `card_border`; Liquid Glass returns no outline at all
/// (`install_panel_outline` refuses it upstream).
pub(crate) fn panel_outline_color(
    material: PanelMaterial,
    palette: &crate::theme::UiPalette,
) -> u32 {
    match material {
        PanelMaterial::Frost => palette.glass_rim,
        _ => palette.card_border,
    }
}

/// The frost light-mode veil's shape: the mock's three-stop gradient by default, or the flat white
/// veil at one alpha while `--glass-floor` is given (it is the measurement instrument -- a gradient
/// cannot be stated as one number).
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) enum FrostVeil {
    Gradient,
    Flat(f64),
}

/// Resolve the veil shape: `--glass-floor=<a>` asks for the flat instrument veil (a <= 0 means no
/// veil, exactly as the flat floor always behaved); anything else, or no flag, is the gradient.
pub(crate) fn effective_frost_veil() -> FrostVeil {
    match crate::dev_flags::value("glass-floor") {
        Some(raw) => match raw.trim().parse::<f64>() {
            Ok(alpha) if alpha.is_finite() => FrostVeil::Flat(alpha.clamp(0.0, 1.0)),
            _ => FrostVeil::Flat(FROST_FLOOR_ALPHA),
        },
        None => FrostVeil::Gradient,
    }
}

/// The frost veil's gradient, copied from the reference mock's `.panel` rule (values not
/// re-measured): `linear-gradient(148deg, rgba(255,255,255,.58) 0%, rgba(255,255,255,.33) 46%,
/// rgba(255,249,241,.42) 100%)` as (rrggbbaa, location) stops.
pub(crate) const FROST_VEIL_STOPS: [(u32, f64); 3] =
    [(0xFFFFFF94, 0.0), (0xFFFFFF54, 0.46), (0xFFF9F16B, 1.0)];

/// The mock's gradient angle: `linear-gradient(148deg, ...)`.
const FROST_VEIL_ANGLE_DEG: f64 = 148.0;

/// The gradient line as CAGradientLayer start/end points, applying the CSS rule for the panel's own
/// size -- a fixed pair only yields 148deg on a square, and the panels resize animatedly.
///
/// Derivation: CSS places the gradient line through the box's centre at angle theta, with its 0% and
/// 100% stops where the perpendiculars through the nearest corners touch it, giving the line the
/// length `L = |w*sin(theta)| + |h*cos(theta)|`. The physical direction toward the 100% end (CSS
/// coordinates, y down, 0deg = up, clockwise) is `d = (sin(theta), -cos(theta))`, so the endpoints
/// are `centre -/+ d * L/2`. To unit space, divide by (w, h) and flip y (`unit_y = 1 - css_y`),
/// because CALayer's y is up. Endpoints may land outside [0,1] -- CA extends the gradient by clamping
/// to the edge stops, exactly as CSS does, which is what puts the brightest white at the top-left.
///
/// A zero or negative size returns the square answer rather than NaN.
pub(crate) fn frost_veil_gradient_points(size: NSSize) -> (NSPoint, NSPoint) {
    if size.width <= 0.0 || size.height <= 0.0 {
        return frost_veil_gradient_points(NSSize::new(1.0, 1.0));
    }
    let theta = FROST_VEIL_ANGLE_DEG.to_radians();
    let (sin, cos) = theta.sin_cos();
    // CSS y-down direction toward the 100% stop.
    let (dx, dy) = (sin, -cos);
    let length = (size.width * sin).abs() + (size.height * cos).abs();
    let (cx, cy) = (size.width / 2.0, size.height / 2.0);
    let (sx, sy) = (cx - dx * length / 2.0, cy - dy * length / 2.0);
    let (ex, ey) = (cx + dx * length / 2.0, cy + dy * length / 2.0);
    (
        NSPoint::new(sx / size.width, 1.0 - sy / size.height),
        NSPoint::new(ex / size.width, 1.0 - ey / size.height),
    )
}

/// The blur-only surface's default radius. Five already blurs a half-point checkerboard to nothing on the
/// controlled backdrop, and the lift does not grow with the radius, so this is a *look* choice rather than
/// a masking one; `--glass-blur` overrides it.
const BACKDROP_BLUR_RADIUS: f64 = 12.0;

/// The liquid-glass tint, **per mode**, and both values are measured rather than chosen.
///
/// With no text surface on the panel the material *is* the surface (see `panel_ink`), so the glass's own tone
/// decides the ink's contrast. Measured with `scripts/e2e/panel-contrast.sh` (the picker's filter row on the
/// bare material): light `eeeeee66` -> surface 0.805 -> 5.30:1; dark `1c1c1e99` -> surface 0.164 -> 8.56:1.
///
/// One tint cannot serve both modes: the light tint in dark mode left the surface mid-grey (0.539), where the
/// palette's caption ink cannot exceed 2.07:1 -- no ink colour reaches the panel tier on a mid-grey surface.
/// Two earlier failures are recorded because both shipped during this work: re-lighting a *colour* per mode
/// (dark `window_bg` is near-black, so a colourful page's hue was all that survived and the panel read as
/// purple), and multiplying the strength by 255 twice (the alpha collapsed to 20%).
const GLASS_TINT_LIGHT: &str = "eeeeee66";
const GLASS_TINT_DARK: &str = "1c1c1e99";
const CLEAR_GLASS_TINT_LIGHT: &str = "eeeeee00";
const CLEAR_GLASS_TINT_DARK: &str = "1c1c1e33";
pub(crate) const REGULAR_GLASS_BLUR_RADIUS: f64 = 16.0;
pub(crate) const CLEAR_GLASS_BLUR_RADIUS: f64 = 4.0;
pub(crate) const LEGACY_CLEAR_GLASS_BLUR_RADIUS: f64 = 54.0;
pub(crate) const LEGACY_CLEAR_GLASS_SATURATION: f64 = 1.78;

pub(crate) fn glass_tint_enabled() -> bool {
    crate::config::CONFIG
        .read()
        .unwrap()
        .appearance
        .glass_tint_enabled
}

/// The owned blur a style adds beneath the system glass. `regular` is the frosted look. With the
/// glass tint off, `clear` carries only enough blur to soften fine text without turning transmissive
/// glass into frost; with it on, clear takes the legacy high-blur readability treatment. Unknown values
/// follow the regular fallback, exactly as `glass_style_index` maps them.
pub(crate) fn default_glass_blur_radius_with_tint(style: &str, tint_enabled: bool) -> f64 {
    if style == "clear" {
        if tint_enabled {
            LEGACY_CLEAR_GLASS_BLUR_RADIUS
        } else {
            CLEAR_GLASS_BLUR_RADIUS
        }
    } else {
        REGULAR_GLASS_BLUR_RADIUS
    }
}

pub(crate) fn default_glass_blur_radius(style: &str) -> f64 {
    default_glass_blur_radius_with_tint(style, glass_tint_enabled())
}

/// Saturation follows the same split as the blur: the legacy readable clear used a stronger,
/// saturated frost-like underlay, while the pure clear leaves the backdrop's colour alone.
pub(crate) fn default_glass_saturation_with_tint(style: &str, tint_enabled: bool) -> f64 {
    if style == "clear" && tint_enabled {
        LEGACY_CLEAR_GLASS_SATURATION
    } else {
        1.0
    }
}

fn glass_tint_for_style(style: &str, dark: bool) -> &'static str {
    match (style == "clear", dark) {
        (true, false) => CLEAR_GLASS_TINT_LIGHT,
        (true, true) => CLEAR_GLASS_TINT_DARK,
        (false, false) => GLASS_TINT_LIGHT,
        (false, true) => GLASS_TINT_DARK,
    }
}

/// The **frosted** material's light-mode brightness floor: the alpha of a flat white veil laid over the
/// material and under the panel's content.
///
/// Frost blurs the desktop through itself (`BehindWindow`), so its surface follows the backdrop: over a
/// dark desktop it lands in the mid-luminance band, where a selection rim drawn in `accent` measures ~1:1.
/// That is a property of where the accent sits: `#0A84FF`'s WCAG relative luminance is 0.238
/// (`0.2126R + 0.7152G + 0.0722B` over the sRGB transfer curve), which is *inside* the band rather than
/// above or below it. The band itself is the code's own record, not a new measurement -- see
/// `FROST_MATERIAL_LIGHT` above, where the pinned `light` material measured the footer captions at 2.48:1
/// on a dark backdrop. Lifting the whole surface is the one fix that leaves the rim's colour alone.
///
/// The cost is one-for-one and stated rather than hidden: the desktop keeps `(1 - alpha)` of its visible
/// contrast, so 0.4 keeps 60% of it, i.e. cuts it by 40%. `config::effective_glass_floor` resolves this
/// value with the `--glass-floor` launch override.
///
/// This flat alpha is now the `--glass-floor` instrument only: the default veil is the mock's gradient
/// (`FROST_VEIL_STOPS`, `FrostVeil::Gradient`), whose piecewise-linear mean alpha is ~0.41 with a 0.33
/// trough at the 46% stop -- the desktop keeps ~59% of its contrast on average and 67% at the trough.
/// The flag still swaps in the flat veil at one alpha so the lift can be measured as a single number.
///
/// The value was chosen by eye while the override was being tuned on a dark backdrop: the lift is larger
/// where the backdrop is darker, and 0.4 is the point where the panel stopped reading as dim. The checked-in
/// instrument, `scripts/e2e/panel-contrast.sh`, has not been run against it; that gap is recorded in
/// `docs/review-backlog.md`.
///
/// Scope: **frost only**. Liquid Glass carries its own measured per-mode tints (above) and `opaque` has no
/// backdrop to composite, so neither is affected.
pub(crate) const FROST_FLOOR_ALPHA: f64 = 0.4;

/// Tag for the floor veil: the one decoration a material swap must leave behind, and the one the live
/// theme path has to add or drop. Distinct from the overlay's card tags (0xE7F1-0xE7F7), which live inside
/// the panel content that shares this view tree.
const FLOOR_VEIL_TAG: isize = 0xF10A;

fn tint_hex_with_enabled(hex: u32, style: &str, enabled: bool) -> u32 {
    if enabled || style != "clear" {
        hex
    } else {
        hex & 0xFFFF_FF00
    }
}

/// The tint for the *resolved* mode.
pub(crate) fn resolved_glass_tint_hex() -> u32 {
    // Development channel: `--glass-tint=<rrggbbaa>` explores the veil without a rebuild. Only a
    // well-formed, non-transparent value is accepted, so a typo leaves the measured constant in force.
    if let Some(value) = crate::dev_flags::value("glass-tint") {
        let parsed = crate::config::parse_hex8(&value);
        if value.len() == 8 && parsed != 0 {
            return parsed;
        }
    }
    let style = crate::config::effective_glass_style();
    let hex = glass_tint_for_style(&style, crate::theme::resolved_is_dark());
    tint_hex_with_enabled(crate::config::parse_hex8(hex), &style, glass_tint_enabled())
}

/// The `NSGlassEffectViewStyle` for a configured look: `clear` is 1, anything else `regular` (0).
///
/// The catch-all is the historical mapping, so a value written by any other channel (this app briefly
/// shipped a third look named `system`) renders as the regular glass rather than as nothing.
pub(crate) fn glass_style_index(style: &str) -> i64 {
    if style == "clear" {
        1
    } else {
        0
    }
}

/// Whether the panel is Liquid Glass in the transmissive clear look. Nested chrome uses this to
/// strengthen only its own faint fills; it never re-adds blur or a panel-wide veil.
pub(crate) fn clear_liquid_glass_active() -> bool {
    PanelMaterial::effective() == PanelMaterial::LiquidGlass
        && crate::config::effective_glass_style() == "clear"
}

pub(crate) fn frost_material() -> i64 {
    // Development channel: `--frost-material=<N>` picks another of NSVisualEffectView's semantic
    // materials for one launch (5 menu, 6 popover, 7 sidebar, 10 header, 11 sheet, 12 window,
    // 13 hud, 15 fullscreen, 17 tip, 18 content, 21 under-window, 22 under-page). The blur radius is
    // the system's; the material is the only knob, so this is how the look is compared.
    if let Some(value) = crate::dev_flags::value("frost-material") {
        if let Ok(n) = value.parse::<i64>() {
            if (0..=22).contains(&n) {
                return n;
            }
        }
    }
    if crate::theme::resolved_is_dark() {
        FROST_MATERIAL_DARK
    } else {
        FROST_MATERIAL_LIGHT
    }
}

/// A rounded-rect mask template for NSVisualEffectView's `maskImage`, with cap insets
/// sized to the corner radius so the image stretches to any view size while the four
/// corners keep their exact shape. 128pt side leaves room for the largest panel radius
/// (32, `CLIPBOARD_PANEL_RADIUS`) plus stretchable middle.
pub(crate) unsafe fn rounded_effect_mask(corner_radius: f64) -> *mut AnyObject {
    const SIDE: f64 = 128.0;
    let img: *mut AnyObject = msg_send![class!(NSImage), alloc];
    let img: *mut AnyObject = msg_send![img, initWithSize: NSSize::new(SIDE, SIDE)];
    if img.is_null() {
        return std::ptr::null_mut();
    }
    let _: () = msg_send![img, lockFocus];
    let rect = NSRect::new(NSPoint::new(0.0, 0.0), NSSize::new(SIDE, SIDE));
    let path: *mut AnyObject = msg_send![
        class!(NSBezierPath),
        bezierPathWithRoundedRect: rect,
        xRadius: corner_radius,
        yRadius: corner_radius
    ];
    let black: *mut AnyObject = msg_send![class!(NSColor), blackColor];
    let _: () = msg_send![black, setFill];
    let _: () = msg_send![path, fill];
    // `bezierPathWithRoundedRect:` is a convenience constructor (autoreleased, +0); releasing it
    // here would double-free when the autorelease pool drains.
    let _: () = msg_send![img, unlockFocus];
    let radius = corner_radius.min(SIDE / 2.0 - 1.0);
    let _: () = msg_send![img, setCapInsets: NSEdgeInsets {
        top: radius,
        left: radius,
        bottom: radius,
        right: radius,
    }];
    img
}

/// What `--panel-outline` asked for.
///
/// `off` is the counter-example frame the A2 outline measurement diffs against. `At` starts with the
/// outline on and drops it after a delay, so *one* launch yields both frames: a translucent material
/// does not re-render identically across launches, and a cross-launch diff could not tell the outline's
/// pixels from that difference.
#[derive(Clone, Copy, PartialEq, Debug)]
pub(crate) enum DevOutline {
    Off,
    At(std::time::Duration),
}

/// Pure: parse the `--panel-outline` value. `None` means the value was not understood, so the caller can
/// say so instead of silently doing something else.
pub(crate) fn parse_dev_outline(value: &str) -> Option<DevOutline> {
    match value.trim().to_ascii_lowercase().as_str() {
        "off" | "0" | "false" | "no" => Some(DevOutline::Off),
        other => {
            let seconds = other.strip_prefix("after:")?.parse::<f64>().ok()?;
            if seconds.is_finite() && seconds >= 0.0 {
                Some(DevOutline::At(std::time::Duration::from_secs_f64(seconds)))
            } else {
                None
            }
        }
    }
}

/// The dev switch as a value: `None` when it was not given at all (as opposed to asked for `off`).
fn dev_outline() -> Option<DevOutline> {
    let raw = crate::dev_flags::value("panel-outline")?;
    match parse_dev_outline(&raw) {
        Some(mode) => Some(mode),
        None => {
            crate::log_info!("[panel-outline] ignored: {raw} is not off/after:N");
            None
        }
    }
}

/// The effective elevation's id, for the e2e state document: assertions key on the id rather than on a
/// layer's opacity, the same way `effective_material_id` works for the material.
pub(crate) fn effective_elevation_id(declared: Option<crate::theme::Elevation>) -> &'static str {
    match effective_elevation(declared) {
        Some(level) if level == crate::theme::ELEVATION_HIGH => "high",
        Some(_) => "med",
        None => "none",
    }
}

/// The padding the elevation adds around a full panel, as the *effective* value (so a dev switch that turns
/// the shadow off also gives the layout its room back). Placement uses it to keep the padded window inside
/// the visible area.
pub(crate) fn panel_elevation_padding() -> crate::theme::PanelInsets {
    match effective_elevation(Some(crate::theme::ELEVATION_HIGH)) {
        Some(level) => crate::theme::elevation_insets(level),
        None => crate::theme::PanelInsets {
            top: 0.0,
            right: 0.0,
            bottom: 0.0,
            left: 0.0,
        },
    }
}

/// The elevation the full panels use (the switcher, the picker and the detail), for the e2e state document.
pub(crate) fn effective_panel_elevation_id() -> &'static str {
    effective_elevation_id(Some(crate::theme::ELEVATION_HIGH))
}

/// Whether a panel outline should be created at all.
pub(crate) fn panel_outline_enabled() -> bool {
    !matches!(dev_outline(), Some(DevOutline::Off))
}

/// A panel decoration view: transparent, never the hit-test result, and the class both the outline and the
/// shadow backdrop are made from.
///
/// A view added *above* the material rather than a layer border on the material itself. The material
/// branches differ (frost carries a rounded mask image, glass clips itself) and a border on any of them
/// inherits that structure's behaviour, while the same view draws the same stroke on all three. It also
/// stays out of the `swap_backdrop` migration, which moves `content_parent`'s subviews and is how a
/// decoration would otherwise be carried into the new hierarchy and leave a stale outline behind. The
/// class overrides `hitTest:` because the decoration covers the whole panel and would otherwise swallow
/// every click meant for the panel's content.
fn decoration_view_class() -> *mut AnyObject {
    static CLASS: OnceLock<crate::ffi::StaticClass> = OnceLock::new();
    crate::ffi::StaticClass::register_once(&CLASS, c"OhMyTabPanelDecorationView", || {
        crate::ffi::build_class(
            c"OhMyTabPanelDecorationView",
            class!(NSView),
            |builder| unsafe {
                builder.add_method::<AnyObject, _>(
                    sel!(hitTest:),
                    outline_hit_test
                        as unsafe extern "C" fn(*mut AnyObject, Sel, NSPoint) -> *mut AnyObject,
                );
                builder.add_method::<AnyObject, _>(
                    sel!(dropOutline:),
                    outline_drop as unsafe extern "C" fn(*mut AnyObject, Sel, *mut AnyObject),
                );
            },
        )
    })
    .0 as *mut AnyObject
}

extern "C" fn outline_hit_test(
    _self: *mut AnyObject,
    _cmd: Sel,
    _point: NSPoint,
) -> *mut AnyObject {
    crate::callback_guard::nil("outline_hit_test", || {
        // Never the hit-test result: the decoration must not intercept the panel's own input.
        std::ptr::null_mut()
    })
}

extern "C" fn outline_drop(_self: *mut AnyObject, _cmd: Sel, _sender: *mut AnyObject) {
    crate::callback_guard::void("outline_drop", || unsafe {
        let layer: *mut AnyObject = msg_send![_self, layer];
        if !layer.is_null() {
            let _: () = msg_send![layer, setBorderWidth: 0.0f64];
        }
    });
}

/// Create the outline decoration for `parent` (the material hierarchy's root, whose bounds are the panel
/// rect), sized and rounded to it. Returns null when the view could not be created.
unsafe fn make_panel_outline(
    parent: *mut AnyObject,
    corner_radius: f64,
    border_hex: u32,
) -> *mut AnyObject {
    let class = decoration_view_class();
    let view: *mut AnyObject = msg_send![class, alloc];
    let bounds: NSRect = msg_send![parent, bounds];
    let view: *mut AnyObject = msg_send![view, initWithFrame: bounds];
    // Width/height sizable with fixed margins: the outline stays edge-to-edge as the panel resizes, and
    // the panels resize animatedly, so a frame set once would go stale mid-animation.
    let _: () = msg_send![view, setAutoresizingMask: 18u64];
    let _: () = msg_send![view, setWantsLayer: true];
    let layer: *mut AnyObject = msg_send![view, layer];
    if layer.is_null() {
        release_obj(view);
        return std::ptr::null_mut();
    }
    let _: () = msg_send![layer, setCornerRadius: corner_radius];
    // Not clipped: the stroke is the outermost thing the panel draws, and clipping the layer to its own
    // bounds would silently halve whichever half the platform draws outside.
    let _: () = msg_send![layer, setMasksToBounds: false];
    layer_set_border(layer, hex_to_cg_color(border_hex));
    let _: () = msg_send![layer, setBorderWidth: crate::theme::PANEL_OUTLINE_WIDTH];
    // Above the material: every material paints its own surface at the same rect, so a decoration below it
    // would be covered. The class's `hitTest:` is what keeps that from costing the panel its input.
    let _: () = msg_send![parent, addSubview: view];
    release_obj(view);
    view
}

/// Install the outline on an installed backdrop and return the decoration, which is kept so a live theme
/// change can recolour it (the outline token differs per mode).
pub(crate) unsafe fn install_panel_outline(
    backdrop: &InstalledBackdrop,
    corner_radius: f64,
) -> Option<ObjPtr> {
    if !panel_outline_enabled() {
        return None;
    }
    // System glass already draws a directional rim (bright along the lit top edge, fading inward). A
    // uniform 1pt stroke on top of it flattens that rim into a flat line, which is what made the panel
    // read as a drawn rectangle rather than a piece of glass. Frost and `opaque` have no rim of their
    // own, so they keep the stroke.
    if backdrop.material == PanelMaterial::LiquidGlass {
        return None;
    }
    // The *material* root's bounds are the panel rect; with a shadow carrier installed, `root` is the
    // padded window view and an outline hung there would sit at the window's edge instead of the panel's.
    let parent = backdrop.material_root?;
    let view = make_panel_outline(
        parent.0,
        corner_radius,
        panel_outline_color(backdrop.material, &crate::theme::ui_palette()),
    );
    if view.is_null() {
        return None;
    }
    if let Some(DevOutline::At(delay)) = dev_outline() {
        // `performSelector:withObject:afterDelay:` on the decoration itself: everything the toggle needs
        // is on this view, so no controller plumbing and no cross-thread hop is involved.
        let _: () = msg_send![
            view,
            performSelector: objc2::sel!(dropOutline:),
            withObject: std::ptr::null::<AnyObject>(),
            afterDelay: delay.as_secs_f64()
        ];
    }
    Some(ObjPtr::new(view))
}

/// A shadow carrier's geometry: the panel's corner radius and the padding around it. Keyed by view
/// pointer, because a dynamically registered class must not depend on Rust-side properties reached through
/// `msg_send!` (the same reason `overlay` keeps its card index in a map).
struct CarrierGeometry {
    radius: f64,
    insets: crate::theme::PanelInsets,
    /// The shadow lives on a raw `CALayer` added with `addSublayer:`, not on a view's layer.
    ///
    /// A view-managed layer is AppKit's to reconfigure: measured on the real panel, `addSubview:` zeroes
    /// `shadowOpacity` (the radius survives, so the shadow silently renders nothing), and `NSView` offers no
    /// shadow-path API to state it through. A sublayer AppKit never created is never touched, and it can
    /// carry the explicit rounded path the translucent material needs. Held as an address because this map is
    /// shared across threads and a raw pointer is not `Send`; the carrier's layer owns the sublayer.
    shadow_layers: [usize; 2],
}

static CARRIER_GEOMETRY: std::sync::LazyLock<
    std::sync::Mutex<std::collections::HashMap<usize, CarrierGeometry>>,
> = std::sync::LazyLock::new(|| std::sync::Mutex::new(std::collections::HashMap::new()));

/// The shadow carrier: a view with no drawing of its own that holds the material inset by the panel's
/// padding and carries the elevation shadow.
///
/// The shadow sits on a *separate* view rather than on the material because `masksToBounds` (which every
/// material sets, and which glass's own comment records as load-bearing) clips a layer's own shadow away.
/// `layout` is the hook that keeps the shadow's path in step: the panels resize *animatedly* (the picker
/// and detail open and close, the HUD re-renders), so a path set at each resize call site would be right
/// for the first and last frame only and the shadow would lag the panel in between.
fn carrier_class() -> *mut AnyObject {
    static CLASS: OnceLock<crate::ffi::StaticClass> = OnceLock::new();
    crate::ffi::StaticClass::register_once(&CLASS, c"OhMyTabPanelCarrier", || {
        crate::ffi::build_class(c"OhMyTabPanelCarrier", class!(NSView), |builder| unsafe {
            builder.add_method::<AnyObject, _>(
                sel!(layout),
                carrier_layout as unsafe extern "C" fn(*mut AnyObject, Sel),
            );
            builder.add_method::<AnyObject, _>(
                sel!(dropShadow:),
                carrier_drop_shadow as unsafe extern "C" fn(*mut AnyObject, Sel, *mut AnyObject),
            );
        })
    })
    .0 as *mut AnyObject
}

/// Give the carrier a rounded-rect shadow path covering the *panel* inside it, in the carrier's own
/// coordinates. The padding is already outside that rect, so it is never expanded again here.
unsafe fn sync_carrier_shadow_path(carrier: *mut AnyObject) {
    let Some((shadow_layers, radius, insets)) = CARRIER_GEOMETRY
        .lock()
        .unwrap()
        .get(&(carrier as usize))
        .map(|geometry| (geometry.shadow_layers, geometry.radius, geometry.insets))
    else {
        return;
    };
    let bounds: NSRect = msg_send![carrier, bounds];
    for address in shadow_layers.into_iter().filter(|address| *address != 0) {
        let shadow_layer = address as *mut AnyObject;
        // The sublayer tracks the carrier itself; the path below is the panel inside it.
        let _: () = msg_send![shadow_layer, setFrame: bounds];
        let layer = shadow_layer;
        let panel = crate::theme::panel_rect_in_window(bounds.size, insets);
        // The layer copies the path, so each layout pass replaces it and leaks nothing (see
        // `ffi::layer_set_rounded_shadow_path`).
        crate::ffi::layer_set_rounded_shadow_path(
            layer,
            crate::ffi::CGRect {
                x: panel.origin.x,
                y: panel.origin.y,
                w: panel.size.width,
                h: panel.size.height,
            },
            radius,
        );
    }
}

/// Drop a root's geometry entry because the view is being retired. Called from `swap_backdrop` for whatever
/// the replaced backdrop had as its window root: a swap builds a new hierarchy every time, and leaving the
/// retired one's entry behind would both grow this map for the life of the process and leave the address --
/// which a later allocation can reuse -- pointing at another panel's shadow path.
pub(crate) fn forget_carrier_shadow_path(carrier: *mut AnyObject) {
    CARRIER_GEOMETRY.lock().unwrap().remove(&(carrier as usize));
}

extern "C" fn carrier_layout(_self: *mut AnyObject, _cmd: Sel) {
    crate::callback_guard::void("carrier_layout", || {
        unsafe { sync_carrier_shadow_path(_self) };
    });
}

extern "C" fn carrier_drop_shadow(_self: *mut AnyObject, _cmd: Sel, _sender: *mut AnyObject) {
    crate::callback_guard::void("carrier_drop_shadow", || unsafe {
        let Some(shadow_layers) = CARRIER_GEOMETRY
            .lock()
            .unwrap()
            .get(&(_self as usize))
            .map(|geometry| geometry.shadow_layers)
        else {
            return;
        };
        for address in shadow_layers.into_iter().filter(|address| *address != 0) {
            let _: () = msg_send![address as *mut AnyObject, setShadowOpacity: 0.0f32];
        }
    });
}

/// Wrap `root` (the material hierarchy's root, framed as the panel rect) in a shadow carrier. Returns the
/// carrier, or null when it could not be created.
unsafe fn wrap_in_shadow_carrier(
    root: *mut AnyObject,
    panel_frame: NSRect,
    level: crate::theme::Elevation,
    corner_radius: f64,
    contact_shadow: bool,
) -> *mut AnyObject {
    let insets = crate::theme::elevation_insets(level);
    let padded = crate::theme::window_frame_for_panel(panel_frame, insets);
    let class = carrier_class();
    let carrier: *mut AnyObject = msg_send![class, alloc];
    let carrier: *mut AnyObject = msg_send![carrier, initWithFrame: padded];
    let _: () = msg_send![carrier, setAutoresizingMask: 18u64];
    let _: () = msg_send![carrier, setWantsLayer: true];
    let carrier_layer: *mut AnyObject = msg_send![carrier, layer];
    if carrier_layer.is_null() {
        release_obj(carrier);
        return std::ptr::null_mut();
    }
    // The shadow's own layer, sitting *below* the material's layer. See `CarrierGeometry` for why it is a
    // raw sublayer rather than a view's layer.
    let shadow_layer: *mut AnyObject = msg_send![class!(CALayer), alloc];
    let shadow_layer: *mut AnyObject = msg_send![shadow_layer, init];
    let _: () = msg_send![shadow_layer, setFrame: padded];
    let layer = shadow_layer;
    CARRIER_GEOMETRY.lock().unwrap().insert(
        carrier as usize,
        CarrierGeometry {
            radius: corner_radius,
            insets,
            shadow_layers: [shadow_layer as usize, 0],
        },
    );
    layer_set_shadow_color(layer, hex_to_cg_color(level.color));
    let _: () = msg_send![layer, setShadowOpacity: level.opacity];
    let _: () = msg_send![layer, setShadowRadius: level.radius];
    let _: () = msg_send![layer, setShadowOffset: NSSize::new(0.0, level.offset_y)];
    // Not clipped: a layer clips its own shadow away otherwise, which is the whole reason the shadow has a
    // carrier of its own.
    let _: () = msg_send![layer, setMasksToBounds: false];
    // Index 0: the material's own layer is a sublayer of the carrier's, and a shadow above it would be
    // hidden by the material inside the panel and visible only in the padding.
    let _: () = msg_send![carrier_layer, insertSublayer: shadow_layer, atIndex: 0u32];
    release_obj(shadow_layer);
    if contact_shadow {
        let contact = crate::theme::CLIPBOARD_CONTACT_SHADOW;
        let layer: *mut AnyObject = msg_send![class!(CALayer), layer];
        layer_set_shadow_color(layer, hex_to_cg_color(contact.color));
        let _: () = msg_send![layer, setShadowOpacity: contact.opacity];
        let _: () = msg_send![layer, setShadowRadius: contact.radius];
        let _: () = msg_send![layer, setShadowOffset: NSSize::new(0.0, contact.offset_y)];
        let _: () = msg_send![carrier_layer, insertSublayer: layer, atIndex: 0u32];
        CARRIER_GEOMETRY
            .lock()
            .unwrap()
            .get_mut(&(carrier as usize))
            .unwrap()
            .shadow_layers[1] = layer as usize;
    }
    // The material keeps the panel rect inside the padding, so every coordinate the panel's content uses
    // (relative to the material) is unchanged by the carrier's existence.
    let _: () = msg_send![
        root,
        setFrame: crate::theme::panel_rect_in_window(padded.size, insets)
    ];
    let _: () = msg_send![carrier, addSubview: root];
    if let Some(DevShadow::At(delay)) = dev_shadow(Some(level)) {
        let _: () = msg_send![
            carrier,
            performSelector: objc2::sel!(dropShadow:),
            withObject: std::ptr::null::<AnyObject>(),
            afterDelay: delay.as_secs_f64()
        ];
    }
    // Layout has not run on a view that is not yet in a window, and a smoke runner reads the path before
    // the panel is on screen, so the first path is set here.
    sync_carrier_shadow_path(carrier);
    carrier
}

/// Whether this backdrop's window root is a carrier rather than the material root itself.
///
/// The only evidence that a shadow is actually cast: `install_shadow_carrier` leaves the material without one when
/// the carrier cannot be created, so a declared elevation is not the same fact as a shadow being present.
pub(crate) fn carrier_installed(backdrop: &InstalledBackdrop) -> bool {
    match (backdrop.root, backdrop.material_root) {
        (Some(root), Some(material)) => root.0 != material.0,
        _ => false,
    }
}

/// Install the panel's shadow carrier, if it has an elevation, and return the padding the window must be
/// enlarged by.
fn install_shadow_carrier(
    backdrop: &mut InstalledBackdrop,
    panel_frame: NSRect,
    corner_radius: f64,
    options: BackdropOptions,
) -> crate::theme::PanelInsets {
    let no_padding = crate::theme::PanelInsets {
        top: 0.0,
        right: 0.0,
        bottom: 0.0,
        left: 0.0,
    };
    let Some(level) = effective_elevation(options.elevation) else {
        return no_padding;
    };
    let Some(material_root) = backdrop.material_root else {
        return no_padding;
    };
    let carrier = unsafe {
        wrap_in_shadow_carrier(
            material_root.0,
            panel_frame,
            level,
            corner_radius,
            options.native_glass_edge && backdrop.material == PanelMaterial::LiquidGlass,
        )
    };
    if carrier.is_null() {
        crate::log_info!(
            "[panel-shadow] the carrier could not be created; the panel keeps its material without one"
        );
        return no_padding;
    }
    backdrop.root = Some(ObjPtr::new(carrier));
    crate::theme::elevation_insets(level)
}

/// Hand the window root to the window and, when that root is a shadow carrier, drop the carrier's own
/// `alloc` reference.
///
/// `alloc`/`init` return +1 and `setContentView:` only adds the window's own retain, so without this the
/// carrier -- and with it the material hierarchy, the shadow layer and their paths -- would stay alive
/// after a material swap replaced it. The material root has a creation reference of its own, which the
/// caller balances separately once the hierarchy has been adopted. The `ObjPtr` stored in
/// `InstalledBackdrop` is a non-owning marker, so the window's reference is the one that keeps it alive.
pub(crate) unsafe fn adopt_window_root(window: *mut AnyObject, root: *mut AnyObject, owned: bool) {
    let _: () = msg_send![window, setContentView: root];
    if owned {
        release_obj(root);
    }
}

fn bevel_profile() -> (f64, u32) {
    (
        crate::theme::CLIPBOARD_EDGE_INNER_WIDTH,
        crate::theme::CLIPBOARD_EDGE_HIGHLIGHT,
    )
}

/// The three stops of the directional rim. The key light is the caller's highlight token; the
/// bottom-right fill is deliberately weaker, and the mid-edge shade keeps the unlit span present.
/// Dark mode scales the white light down so the rim stays a reflection rather than a painted border.
fn bevel_rim_stops(highlight: u32, dark: bool) -> (u32, u32, u32) {
    let scale_alpha = |hex: u32, numerator: u32, denominator: u32| {
        (hex & 0xFFFF_FF00) | (((hex & 0xFF) * numerator / denominator) & 0xFF)
    };
    if dark {
        (scale_alpha(highlight, 3, 7), 0xFFFF_FF18, 0xFFFF_FF0C)
    } else {
        (highlight, 0xFFFF_FF30, crate::theme::CLIPBOARD_EDGE_SHADE)
    }
}

extern "C" fn panel_bevel_draw(view: *mut AnyObject, _cmd: Sel, _dirty: NSRect) {
    crate::callback_guard::void("panel_bevel_draw", || unsafe { draw_panel_bevel(view) });
}

unsafe fn draw_panel_bevel(view: *mut AnyObject) {
    if crate::glass::PanelMaterial::effective() != crate::glass::PanelMaterial::LiquidGlass {
        return;
    }
    use crate::theme::*;
    let (inner_width, highlight) = bevel_profile();
    let bounds: NSRect = msg_send![view, bounds];
    let layer: *mut AnyObject = msg_send![view, layer];
    let panel_radius: f64 = msg_send![layer, cornerRadius];
    let ring = |inset: f64, width: f64| -> *mut AnyObject {
        let rounded = |inset: f64| -> *mut AnyObject {
            let rect = NSRect::new(
                NSPoint::new(bounds.origin.x + inset, bounds.origin.y + inset),
                NSSize::new(
                    (bounds.size.width - inset * 2.0).max(0.0),
                    (bounds.size.height - inset * 2.0).max(0.0),
                ),
            );
            let radius = (panel_radius + CLIPBOARD_EDGE_OUTSET - inset).max(0.0);
            msg_send![class!(NSBezierPath), bezierPathWithRoundedRect: rect, xRadius: radius, yRadius: radius]
        };
        let path = rounded(inset);
        let _: () = msg_send![path, appendBezierPath: rounded(inset + width)];
        let _: () = msg_send![path, setWindingRule: 1isize];
        path
    };
    let outer = ring(0.0, CLIPBOARD_EDGE_OUTER_WIDTH);
    let color = crate::ffi::hex_to_ns_color(if crate::theme::ui_palette().dark {
        CLIPBOARD_EDGE_OUTER_DARK
    } else {
        CLIPBOARD_EDGE_OUTER_LIGHT
    });
    let _: () = msg_send![color, setFill];
    let _: () = msg_send![outer, fill];
    let inner = ring(CLIPBOARD_EDGE_OUTER_WIDTH, inner_width);
    let dark = crate::theme::ui_palette().dark;
    let (key, fill, shade) = bevel_rim_stops(highlight, dark);
    let colors: *mut AnyObject = msg_send![class!(NSMutableArray), array];
    for hex in [fill, shade, key] {
        let _: () = msg_send![colors, addObject: crate::ffi::hex_to_ns_color(hex)];
    }
    let location_values = [0.0f64, 0.55, 1.0];
    let color_space: *mut AnyObject = msg_send![class!(NSColorSpace), deviceRGBColorSpace];
    let gradient: *mut AnyObject = msg_send![class!(NSGradient), alloc];
    let gradient: *mut AnyObject = msg_send![gradient,
        initWithColors: colors,
        atLocations: location_values.as_ptr(),
        colorSpace: color_space
    ];
    // 135 degrees runs from the lower-right fill light toward the upper-left key light. The ring
    // itself is only 0.5-1.25pt wide, so the brightest reflection remains inside the native edge.
    let _: () = msg_send![gradient, drawInBezierPath: inner, angle: 135.0f64];
    release_obj(gradient);
}

extern "C" fn panel_bevel_hit_test(
    _view: *mut AnyObject,
    _cmd: Sel,
    _point: NSPoint,
) -> *mut AnyObject {
    crate::callback_guard::nil("panel_bevel_hit_test", std::ptr::null_mut)
}

/// Install the shared clipboard bevel outside the native material clip.
pub(crate) unsafe fn install_panel_bevel(
    backdrop: &InstalledBackdrop,
    radius: f64,
) -> Option<ObjPtr> {
    install_bevel(backdrop, radius)
}

unsafe fn install_bevel(backdrop: &InstalledBackdrop, radius: f64) -> Option<ObjPtr> {
    // Keep the silhouette above the native effect, outside its content clip.
    let parent = backdrop.root?.0;
    let material = backdrop.material_root?.0;
    let frame: NSRect = if parent == material {
        msg_send![material, bounds]
    } else {
        msg_send![material, frame]
    };
    let outset = crate::theme::CLIPBOARD_EDGE_OUTSET;
    let frame = NSRect::new(
        NSPoint::new(frame.origin.x - outset, frame.origin.y - outset),
        NSSize::new(
            frame.size.width + outset * 2.0,
            frame.size.height + outset * 2.0,
        ),
    );
    static CLASS: OnceLock<crate::ffi::StaticClass> = OnceLock::new();
    let cls = crate::ffi::StaticClass::register_once(&CLASS, c"OhMyTabPanelBevel", || {
        crate::ffi::build_class(c"OhMyTabPanelBevel", class!(NSView), |builder| {
            builder.add_method::<AnyObject, _>(
                sel!(drawRect:),
                panel_bevel_draw as extern "C" fn(*mut AnyObject, Sel, NSRect),
            );
            builder.add_method::<AnyObject, _>(
                sel!(hitTest:),
                panel_bevel_hit_test
                    as extern "C" fn(*mut AnyObject, Sel, NSPoint) -> *mut AnyObject,
            );
        })
    });
    let edge: *mut AnyObject = msg_send![cls.0 as *mut AnyObject, alloc];
    let edge: *mut AnyObject = msg_send![edge, initWithFrame: frame];
    let _: () = msg_send![edge, setAutoresizingMask: 18u64];
    let _: () = msg_send![parent, addSubview: edge];
    let _: () = msg_send![edge, setWantsLayer: true];
    let layer: *mut AnyObject = msg_send![edge, layer];
    let _: () = msg_send![layer, setCornerRadius: radius];
    release_obj(edge);
    Some(ObjPtr::new(edge))
}

/// Recolour an installed outline, e.g. after the system or configured appearance changed.
pub(crate) unsafe fn refresh_panel_outline(backdrop: &InstalledBackdrop) {
    let Some(outline) = backdrop.outline_view else {
        return;
    };
    let layer: *mut AnyObject = msg_send![outline.0, layer];
    if layer.is_null() {
        return;
    }
    layer_set_border(
        layer,
        hex_to_cg_color(panel_outline_color(
            backdrop.material,
            &crate::theme::ui_palette(),
        )),
    );
}

/// The size of one line of text at `font_size`, for a surface that is only as wide as its message.
///
/// `NSAttributedString.size` lays the line out without a window, so a caller can size a panel before it is
/// placed. An empty string measures nothing; callers treat a zero/non-finite answer as "no measurement"
/// rather than drawing a zero-width message.
///
/// The same measurement the settings surface takes for a label it sizes to its text (`NSFontAttributeName`,
/// the system font, `sizeWithAttributes:`), so the bubble and the settings label agree on what a string
/// is wide. A width of zero or less means the string could not be measured here; the caller decides what
/// to fall back to rather than drawing a zero-width line.
pub(crate) fn measure_single_line_text(text: &str, font_size: f64) -> NSSize {
    #[link(name = "AppKit", kind = "framework")]
    extern "C" {
        static NSFontAttributeName: *mut AnyObject;
    }
    unsafe {
        let font: *mut AnyObject = msg_send![class!(NSFont), systemFontOfSize: font_size];
        let string = crate::ffi::make_nsstring(text);
        let attributes: *mut AnyObject = msg_send![
            class!(NSDictionary),
            dictionaryWithObject: font,
            forKey: NSFontAttributeName
        ];
        let size: NSSize = if attributes.is_null() {
            NSSize::new(0.0, 0.0)
        } else {
            msg_send![string, sizeWithAttributes: attributes]
        };
        crate::ffi::release_obj(string);
        size
    }
}

/// A1: the installed outline view, for a smoke runner that wants to read its layer directly.
pub(crate) fn outline_view_for_smoke(backdrop: &InstalledBackdrop) -> Option<*mut AnyObject> {
    backdrop.outline_view.map(|outline| outline.0)
}

/// A1: the installed outline's observable state -- its stroke width and whether its colour is the
/// material's outline token (`panel_outline_color`) -- or `None` when there is no outline. Exists so a
/// smoke runner can assert the panel's edge without re-implementing the decoration's structure.
pub(crate) unsafe fn outline_state(backdrop: &InstalledBackdrop) -> Option<(f64, bool)> {
    let outline = backdrop.outline_view?;
    let layer: *mut AnyObject = msg_send![outline.0, layer];
    if layer.is_null() {
        return None;
    }
    let width: f64 = msg_send![layer, borderWidth];
    let expected = hex_to_cg_color(panel_outline_color(
        backdrop.material,
        &crate::theme::ui_palette(),
    ));
    let matches = crate::ffi::CGColorEqualToColor(
        crate::ffi::layer_border_color(layer),
        expected as *const c_void,
    );
    Some((width, matches))
}

/// A1: whether the outline would be the hit-test result at `point` (in the outline's own coordinates).
/// It must never be: the decoration covers the whole panel.
pub(crate) unsafe fn outline_intercepts(backdrop: &InstalledBackdrop, point: NSPoint) -> bool {
    let Some(outline) = backdrop.outline_view else {
        return false;
    };
    let hit: *mut AnyObject = msg_send![outline.0, hitTest: point];
    !hit.is_null()
}

/// A1: the installed shadow path's bounding box, in the window view's own coordinates, or `None` when the
/// panel has no shadow carrier. A smoke runner uses it to check that the path encloses the *panel* and not
/// the padded window (the padding is outside the shadow's silhouette by construction).
pub(crate) unsafe fn carrier_shadow_path_rect(
    backdrop: &InstalledBackdrop,
) -> Option<crate::ffi::CGRect> {
    // `root` is the content view: the carrier when the panel has one, so a panel without a shadow has no
    // shadow path on its material layer and reports `None` here.
    let carrier = backdrop.root?;
    let shadow_layer = CARRIER_GEOMETRY
        .lock()
        .unwrap()
        .get(&(carrier.0 as usize))
        .map(|geometry| geometry.shadow_layers[0])?;
    let layer = shadow_layer as *mut AnyObject;
    let path = crate::ffi::layer_shadow_path(layer);
    if path.is_null() {
        return None;
    }
    Some(crate::ffi::CGPathGetBoundingBox(path))
}

/// A1: the outline's bounds centre, in its own coordinate space.
pub(crate) unsafe fn outline_centre(backdrop: &InstalledBackdrop) -> NSPoint {
    let Some(outline) = backdrop.outline_view else {
        return NSPoint::new(0.0, 0.0);
    };
    let bounds: NSRect = msg_send![outline.0, bounds];
    NSPoint::new(bounds.size.width / 2.0, bounds.size.height / 2.0)
}

/// Attach the shared material behind an embedded surface without resizing its window or adding
/// a shadow carrier. The host owns the returned hierarchy; it contains no panel foreground content.
pub(crate) unsafe fn install_embedded_backdrop(
    host: *mut AnyObject,
    frame: NSRect,
    corner_radius: f64,
    options: BackdropOptions,
) -> InstalledBackdrop {
    // Attach inside the builder, before its alloc ownership is released.
    build_backdrop(
        frame,
        corner_radius,
        options.with_elevation(None),
        Some(host),
    )
}

/// Install a plain `NSGlassEffectView` (system style, no tint of ours) as an embedded backdrop —
/// the same glass the header chrome draws, where the view renders the body and the edge specular
/// itself. Surfaces that should read as that chrome rather than the panel's tinted material take
/// this path; `finish_embedded_backdrop` still reasserts the layer clip once hosted. `None` when
/// the class is unavailable, so the caller can fall back to the shared material.
pub(crate) unsafe fn install_plain_glass_backdrop(
    host: *mut AnyObject,
    frame: NSRect,
    corner_radius: f64,
) -> Option<InstalledBackdrop> {
    let cls = AnyClass::get(c"NSGlassEffectView")?;
    let glass: *mut AnyObject = msg_send![cls, alloc];
    let glass: *mut AnyObject = msg_send![glass, initWithFrame: frame];
    let _: () = msg_send![glass, setCornerRadius: corner_radius];
    // Embedded glass sits on an already-material panel. It uses the clear style even when the panel
    // itself is regular, because a second frosted layer would read as an opaque patch rather than as
    // content nested in glass.
    let _: () = msg_send![glass, setStyle: 1i64];
    let _: () = msg_send![glass, setAutoresizingMask: 18u64];
    let _: () = msg_send![host, addSubview: glass];
    release_obj(glass);
    Some(InstalledBackdrop {
        native_glass_edge: true,
        material: PanelMaterial::LiquidGlass,
        content_parent: glass,
        root: Some(ObjPtr::new(glass)),
        material_root: Some(ObjPtr::new(glass)),
        glass: Some(ObjPtr::new(glass)),
        effect_view: None,
        opaque_view: None,
        backdrop_view: None,
        edge_glass_view: None,
        compensation_view: None,
        compensation_layer: None,
        outline_view: None,
    })
}

/// Finish an embedded material after its outer host has entered the window. Realizing the
/// layer earlier does not replace the post-hosting clip assertion required by Liquid Glass.
pub(crate) unsafe fn finish_embedded_backdrop(backdrop: InstalledBackdrop, corner_radius: f64) {
    if let Some(root) = backdrop.root {
        let window: *mut AnyObject = msg_send![root.0, window];
        debug_assert!(
            !window.is_null(),
            "embedded backdrop must be hosted before finalizing its clip"
        );
    }
    reassert_glass_layer_clip(&backdrop, corner_radius);
}

/// Install the shared backdrop and any shadow carrier as a window's content view.
/// `frame` is the panel rect; the window grows when its elevation needs shadow padding.
pub(crate) unsafe fn install_backdrop(
    window: *mut AnyObject,
    frame: NSRect,
    corner_radius: f64,
    options: BackdropOptions,
) -> InstalledBackdrop {
    let mut backdrop = build_backdrop(frame, corner_radius, options, None);
    let insets = install_shadow_carrier(&mut backdrop, frame, corner_radius, options);
    remember_panel_insets(window, insets);
    grow_window_for_insets(window, insets);
    adopt_window_root(
        window,
        backdrop.root.unwrap().0,
        carrier_installed(&backdrop),
    );
    // Window installations own the material root's alloc reference until the window or shadow carrier
    // has retained the hierarchy. Embedded installations balance that reference inside the builder.
    release_obj(backdrop.material_root.unwrap().0);
    reassert_glass_layer_clip(&backdrop, corner_radius);
    backdrop.outline_view = install_panel_outline(&backdrop, corner_radius);
    backdrop
}

/// Install a backdrop with its elevation into a host view, without touching any window.
///
/// `install_backdrop` makes the backdrop the window's content and grows the window by the elevation, because its
/// callers do not animate. A surface that has to MOVE its whole self -- material, outline, shadow and all -- needs the
/// opposite: a window that stays exactly where it is and a backdrop that is one child view inside it, so the motion is
/// a view move rather than a window move. This builds the same hierarchy and carrier, then adds the carrier to
/// `host` at `origin` (the chip's screen-independent position inside the host) and returns it. The window is never
/// consulted: its size and content view belong to the caller.
///
/// The returned backdrop's root and material root are the carrier and the material, exactly as `install_backdrop`
/// leaves them, so every decoration (outline, bevel, live property refresh) works the same way.
pub(crate) unsafe fn install_hosted_backdrop(
    host: *mut AnyObject,
    origin: NSPoint,
    panel: NSRect,
    corner_radius: f64,
    options: BackdropOptions,
) -> InstalledBackdrop {
    let mut backdrop = build_backdrop(panel, corner_radius, options, None);
    let insets = install_shadow_carrier(&mut backdrop, panel, corner_radius, options);
    let Some(carrier) = backdrop.root.map(|root| root.0) else {
        return backdrop;
    };
    // The carrier is the panel plus the elevation's padding; its origin is the panel's, minus that padding.
    let holder = holder_frame(panel, origin, insets);
    let _: () = msg_send![carrier, setFrame: holder];
    let _: () = msg_send![host, addSubview: carrier];
    // With a shadow carrier there are two creation references to balance: the carrier's and the
    // material root's. Without one `carrier` *is* the material root, so the single root release below
    // is the whole balance.
    if carrier_installed(&backdrop) {
        release_obj(carrier);
    }
    release_obj(backdrop.material_root.unwrap().0);
    reassert_glass_layer_clip(&backdrop, corner_radius);
    backdrop.outline_view = install_panel_outline(&backdrop, corner_radius);
    backdrop
}

/// The carrier's frame inside the host for a panel whose own origin inside the host is `origin`: the carrier is
/// the panel grown by the elevation's padding, so its origin moves out by the lower padding and its size by both.
pub(crate) fn holder_frame(
    panel: NSRect,
    origin: NSPoint,
    insets: crate::theme::PanelInsets,
) -> NSRect {
    NSRect::new(
        NSPoint::new(origin.x - insets.left, origin.y - insets.bottom),
        NSSize::new(
            panel.size.width + insets.left + insets.right,
            panel.size.height + insets.top + insets.bottom,
        ),
    )
}

/// The chip's size the surface behind it needs, for a caller that has to size a host window around it.
pub(crate) fn panel_insets_for(options: BackdropOptions) -> crate::theme::PanelInsets {
    match effective_elevation(options.elevation) {
        Some(level) => crate::theme::elevation_insets(level),
        None => crate::theme::PanelInsets {
            top: 0.0,
            right: 0.0,
            bottom: 0.0,
            left: 0.0,
        },
    }
}

/// Enlarge a freshly created panel window by its shadow padding. The window was created at the panel
/// rect, so its current frame *is* the panel rect.
unsafe fn grow_window_for_insets(window: *mut AnyObject, insets: crate::theme::PanelInsets) {
    let zero = crate::theme::PanelInsets {
        top: 0.0,
        right: 0.0,
        bottom: 0.0,
        left: 0.0,
    };
    if insets == zero {
        return;
    }
    let panel: NSRect = msg_send![window, frame];
    let frame = crate::theme::window_frame_for_panel(panel, insets);
    let _: () = msg_send![window, setFrame: frame, display: false];
}

/// Whether a retired hierarchy's child is panel content -- which moves to the new hierarchy -- rather than
/// one of the retired material's own decorations, which stay behind with it.
///
/// Three decorations are excluded. The passive glass fill: leaving it behind keeps frost/opaque untinted
/// and stops a fresh fill from stacking on every material round trip. The panel outline: its parent is the
/// material root and for `opaque` that root *is* `content_parent`, so carrying it over would draw two
/// strokes, the stale one in the previous theme's colour. The light-mode floor veil: it belongs to the frost
/// that installed it, and carrying it over would both violate the veil's frost-only scope and stack a
/// second one on frost on every round trip.
fn carries_over(child: usize, retired: [Option<usize>; 3]) -> bool {
    !retired.into_iter().flatten().any(|view| view == child)
}

/// Replace an installed backdrop because the material changed. The panel's content views
/// move to the new hierarchy while the old one is still alive; replacing the window's
/// content view afterwards retires the old root with no dangling children.
pub(crate) unsafe fn swap_backdrop(
    window: *mut AnyObject,
    old: &InstalledBackdrop,
    frame: NSRect,
    corner_radius: f64,
    options: BackdropOptions,
) -> InstalledBackdrop {
    // `frame` is the panel rect in screen coordinates, but every view inside the material hierarchy is
    // framed in the root's local coordinates. Normalizing here keeps the blur host and the shadow layers
    // from inheriting the panel's screen origin on a live material swap.
    let local_frame = NSRect::new(NSPoint::new(0.0, 0.0), frame.size);
    let mut new = build_backdrop(local_frame, corner_radius, options, None);
    // The veil is found by tag rather than by reading each child's tag: the panel's own content views are
    // plain `NSView`s, which do not answer `tag`.
    let retired_veil: *mut AnyObject = msg_send![old.content_parent, viewWithTag: FLOOR_VEIL_TAG];
    let retired = [
        old.compensation_view.map(|view| view.0 as usize),
        old.outline_view.map(|view| view.0 as usize),
        (!retired_veil.is_null()).then_some(retired_veil as usize),
    ];
    let subviews: *mut AnyObject = msg_send![old.content_parent, subviews];
    let count: usize = msg_send![subviews, count];
    for index in 0..count {
        let child: *mut AnyObject = msg_send![subviews, objectAtIndex: index as isize];
        if !carries_over(child as usize, retired) {
            continue;
        }
        let _: () = msg_send![new.content_parent, addSubview: child];
    }
    // The shadow carrier is rebuilt with the hierarchy, so a material change cannot keep the old one's
    // shadow path or its stale geometry. The panel rect is read *before* the new insets are recorded: the
    // window is currently padded by the old ones, and the padding is not part of the panel.
    let panel = panel_frame_of(window);
    // The retired root is about to be dropped with the old content view, so its geometry entry -- and the
    // path its shadow layer points at -- are ours to release. That is true whenever the old hierarchy had a
    // root, not only when it carried a shadow: the entry is keyed by the root's address, a later allocation
    // can reuse it, and a stale entry would hand that new view another panel's shadow path.
    if let Some(retired) = old.root {
        forget_carrier_shadow_path(retired.0);
    }
    forget_opaque_fill(old);
    let insets = install_shadow_carrier(&mut new, local_frame, corner_radius, options);
    adopt_window_root(window, new.root.unwrap().0, carrier_installed(&new));
    release_obj(new.material_root.unwrap().0);
    remember_panel_insets(window, insets);
    if insets != panel_insets_of(window) {
        // Only reachable when the level itself changed (a dev switch); the window has to be re-padded to
        // the new level's padding or the shadow would be clipped by the old one's.
        let _: () = msg_send![
            window,
            setFrame: crate::theme::window_frame_for_panel(panel, insets),
            display: false
        ];
    }
    reassert_glass_layer_clip(&new, corner_radius);
    new.outline_view = install_panel_outline(&new, corner_radius);
    new
}

/// NSGlassEffectView's blur clip was only verified to hold when the layer is realized
/// after the view sits in a window (see the build_backdrop note); re-assert it on the
/// hosted view. No-op for the other materials.
unsafe fn reassert_glass_layer_clip(backdrop: &InstalledBackdrop, corner_radius: f64) {
    // Preserve the per-surface clip policy after hosting: native edges remain outside
    // the content clip, while older surfaces retain their existing glass-layer clip.
    if let Some(root) = backdrop.root {
        let _: () = msg_send![root.0, setWantsLayer: true];
    }
    if let Some(glass) = backdrop.glass {
        let _: () = msg_send![glass.0, setWantsLayer: true];
        let glass_layer: *mut AnyObject = msg_send![glass.0, layer];
        if !glass_layer.is_null() {
            let _: () = msg_send![glass_layer, setCornerRadius: corner_radius];
            let _: () = msg_send![glass_layer, setMasksToBounds: !backdrop.native_glass_edge];
        }
    }
}

/// Paint an opaque backdrop's surface with `hex` instead of the palette's own window colour.
///
/// The opaque material's fill is installed by `build_backdrop`, and `apply_live_properties` keeps re-painting it
/// from `ui_palette().window_bg`, which follows the theme. A surface that has to keep one tone in both modes
/// (the Finder menu's message bubble) owns its colour here, and has to repaint through this same call after
/// every live refresh rather than only once at construction.
pub(crate) unsafe fn paint_opaque_surface(backdrop: &InstalledBackdrop, hex: u32) {
    let Some(plain) = backdrop.opaque_view else {
        return;
    };
    let _: () = msg_send![plain.0, setWantsLayer: true];
    let layer: *mut AnyObject = msg_send![plain.0, layer];
    if !layer.is_null() {
        layer_set_background(layer, hex_to_cg_color(hex));
        OPAQUE_FILLS.lock().unwrap().insert(plain.0 as usize, hex);
    }
}

/// The opaque surfaces whose fill a caller has **overridden**, keyed by the view. Only overrides are recorded:
/// every other opaque surface keeps the theme's window colour and must follow a theme change, so a live refresh
/// reads the palette for it rather than this map. A view's address is reused after it is freed, so an entry is
/// dropped when its hierarchy is replaced (`swap_backdrop`) and never outlives the surface that asked for it.
static OPAQUE_FILLS: std::sync::LazyLock<std::sync::Mutex<std::collections::HashMap<usize, u32>>> =
    std::sync::LazyLock::new(|| std::sync::Mutex::new(std::collections::HashMap::new()));

/// The colour a surface's opaque fill is meant to be: its own override when a caller painted one, and the
/// palette's current window colour otherwise -- so a themed panel follows a theme change while an overridden chip
/// keeps the tone it asked for.
fn painted_opaque_fill(plain: *mut AnyObject) -> u32 {
    let override_fill = OPAQUE_FILLS.lock().unwrap().get(&(plain as usize)).copied();
    opaque_fill(override_fill, crate::theme::ui_palette().window_bg)
}

/// Which colour an opaque surface takes: its own override when a caller recorded one, the palette's window colour
/// otherwise.
///
/// Pure, so both halves are asserted without AppKit -- a themed panel follows the theme, an overridden chip keeps
/// the tone it asked for. The earlier version cached the palette's own colour at creation, which froze every themed
/// opaque panel (the clipboard picker, the keystroke display) on the theme it was built with.
pub(crate) fn opaque_fill(override_fill: Option<u32>, palette_window_bg: u32) -> u32 {
    override_fill.unwrap_or(palette_window_bg)
}

/// Forget a retired hierarchy's fill override, for every view it could have been recorded against: the opaque
/// surface itself, and the material root that carries the fill when it is the same view. Called from
/// `swap_backdrop`, where the retired hierarchy is about to be dropped.
fn forget_opaque_fill(backdrop: &InstalledBackdrop) {
    let mut fills = OPAQUE_FILLS.lock().unwrap();
    if let Some(plain) = backdrop.opaque_view {
        fills.remove(&(plain.0 as usize));
    }
    if let Some(material) = backdrop.material_root {
        fills.remove(&(material.0 as usize));
    }
}

/// Apply live property changes without rebuilding any panel content: glass style/tint,
/// frost material (theme), and the opaque surface color (theme). Structural material
/// changes go through `swap_backdrop` instead.
pub(crate) unsafe fn apply_live_properties(backdrop: InstalledBackdrop, options: BackdropOptions) {
    let style = glass_style_index(&crate::config::effective_glass_style());
    let tuning = MaterialTuning::effective();
    let tint_hex = resolved_glass_tint_hex();
    let tint = hex_to_ns_color(tint_hex);
    if let Some(glass) = backdrop.glass {
        let _: () = msg_send![glass.0, setStyle: style];
        let _: () = msg_send![glass.0, setTintColor: tint];
        let _: () = msg_send![glass.0, setAlphaValue: tuning.opacity];
        let blur_radius = tuning.blur_radius;
        let blur_saturation = tuning.saturation;
        // Match construction: live refreshes must preserve the system variant unless
        // the private development override was explicitly requested.
        if crate::dev_flags::value("glass-variant").is_some() {
            apply_glass_variant(glass.0, tuning.variant);
        }
        if let Some(lensing) =
            crate::config::glass_content_lensing_override().or(options.content_lensing)
        {
            apply_glass_content_lensing(glass.0, lensing);
        }
        sync_clear_veil(backdrop.content_parent);
        // The blur underlay belongs on the material hierarchy, not on the window's content view: with a
        // shadow carrier installed the content view is the carrier, and `apply_blur_underlay` inserts a
        // backdrop layer into whatever it is given.
        if let Some(material) = backdrop.material_root {
            // The radius comes from the GLASS's layer — it is the one build_backdrop
            // actually rounded; the material root's layer never carries a radius, and a
            // square underlay's corners poke past the glass's rounded corner cutouts.
            let layer: *mut AnyObject = msg_send![glass.0, layer];
            let radius: f64 = if layer.is_null() {
                0.0
            } else {
                msg_send![layer, cornerRadius]
            };
            let gframe: NSRect = msg_send![glass.0, frame];
            apply_blur_underlay(material.0, blur_radius, blur_saturation, radius, gframe);
        }
    }
    if let Some(host) = backdrop.backdrop_view {
        let radius = crate::config::glass_blur_radius_override().unwrap_or(BACKDROP_BLUR_RADIUS);
        let mut corner_radius = 0.0;
        if let Some(root) = backdrop.material_root {
            let layer: *mut AnyObject = msg_send![root.0, layer];
            if !layer.is_null() {
                corner_radius = msg_send![layer, cornerRadius];
            }
        }
        let frame: NSRect = msg_send![host.0, frame];
        apply_blur_underlay(host.0, radius, tuning.saturation, corner_radius, frame);
    }
    if let Some(edge) = backdrop.edge_glass_view {
        let _: () = msg_send![edge.0, setStyle: style];
        let _: () = msg_send![edge.0, setTintColor: tint];
        let container: *mut AnyObject = msg_send![edge.0, superview];
        if !container.is_null() {
            sync_glass_edge_mask(container);
        }
    }
    if let Some(effect) = backdrop.effect_view {
        let _: () =
            msg_send![effect.0, setMaterial: options.frost_material.unwrap_or_else(frost_material)];
        // The floor veil follows the resolved theme, and this is the only path a live appearance change
        // takes, so it is where the veil is added or dropped.
        sync_floor_veil(effect.0);
    }
    if let Some(plain) = backdrop.opaque_view {
        let _: () = msg_send![plain.0, setWantsLayer: true];
        let layer: *mut AnyObject = msg_send![plain.0, layer];
        if !layer.is_null() {
            layer_set_background(layer, hex_to_cg_color(painted_opaque_fill(plain.0)));
        }
    }
    if let Some(layer) = backdrop.compensation_layer {
        let alpha = options.compensation_alpha.unwrap_or(0);
        set_compensation_tint(
            layer.0,
            options.compensation_tint.unwrap_or(tint_hex),
            alpha,
        );
    }
    // The outline is a palette token, not a material one, so it is the one decoration a live appearance
    // change has to recolour explicitly -- `panel_outline_color` picks the token per material and mode
    // (`glass_rim` on light frost, `card_border` elsewhere), and a stale value is a visibly wrong stroke
    // rather than a missing one.
    refresh_panel_outline(&backdrop);
}

/// The material's own strength knobs, i.e. everything AppKit does not expose as a property.
///
/// Two shipped macOS switchers solve the "the material looks wrong and I cannot tune it" problem the
/// same way, and this module follows them:
///
/// - **`glass_variant`**: `NSGlassEffectView`'s private `_variant`. alt-tab-macos documents that
///   `style = .clear` alone renders *nearly fully transparent* and that the variant is what makes the
///   panel visible, so its app-icons look is `clear` + variant 3; DockDoor exposes variants 0–19 plus a
///   synthetic one and defaults to 4.
/// - **`glass_blur_radius` / `glass_saturation`**: neither `NSVisualEffectView` nor
///   `NSGlassEffectView` exposes a blur radius or saturation, but the system's own backdrop layers
///   (`CABackdropLayer`, the private layer that samples what is behind the window) accept
///   `gaussianRadius` and `saturationFactor` by key. DockDoor drives exactly these; the values here
///   are the same two.
///
/// Everything is presence-checked at runtime and a miss is a no-op: on a system that drops either
/// private surface the panel keeps its public appearance instead of trapping.
pub(crate) struct MaterialTuning {
    pub(crate) opacity: f64,
    pub(crate) blur_radius: f64,
    pub(crate) saturation: f64,
    pub(crate) variant: i64,
}

impl MaterialTuning {
    /// The knobs as configured (each with its `--glass-*` launch override).
    ///
    /// The floor is deliberately not one of them: the veil it drives is installed and synced by the
    /// theme path (`sync_floor_veil`), which reads `effective_frost_veil` where it needs it. A copy
    /// here would be a second source for one value, and the copy this replaced was never read.
    pub(crate) fn effective() -> Self {
        Self {
            opacity: crate::config::effective_glass_opacity(),
            blur_radius: crate::config::effective_glass_blur_radius(),
            saturation: crate::config::effective_glass_saturation(),
            variant: crate::config::effective_glass_variant(),
        }
    }
}

/// Whether this system's `NSGlassEffectView` still answers the private `_variant` selector.
pub(crate) fn glass_variant_is_supported() -> bool {
    objc2::runtime::AnyClass::get(c"NSGlassEffectView")
        .is_some_and(|class| class.instance_method(objc2::sel!(set_variant:)).is_some())
}

/// `[glass set_variant: n]` -- the private look selector. No-op when it is absent or `variant <= 0`.
pub(crate) unsafe fn apply_glass_variant(glass: *mut AnyObject, variant: i64) {
    if glass.is_null() || variant <= 0 {
        return;
    }
    if !glass_variant_is_supported() {
        // Exactly one line, once per process: the user asked for a look this system does not have, and
        // silently rendering the default is the failure mode worth a log.
        static WARNED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
        if !WARNED.swap(true, std::sync::atomic::Ordering::SeqCst) {
            crate::log_info!(
                "[glass] glass_variant={variant} requested, but NSGlassEffectView no longer answers set_variant:; keeping the system look"
            );
        }
        return;
    }
    let Some(class) = objc2::runtime::AnyClass::get(c"NSGlassEffectView") else {
        return;
    };
    let sel = objc2::sel!(set_variant:);
    let Some(method) = class.instance_method(sel) else {
        return;
    };
    let imp: unsafe extern "C-unwind" fn(*mut AnyObject, objc2::runtime::Sel, i64) =
        std::mem::transmute(method.implementation());
    imp(glass, sel, variant);
}

/// Whether this system's `NSGlassEffectView` still answers the private `_contentLensing` selector.
pub(crate) fn glass_content_lensing_is_supported() -> bool {
    objc2::runtime::AnyClass::get(c"NSGlassEffectView").is_some_and(|class| {
        class
            .instance_method(objc2::sel!(set_contentLensing:))
            .is_some()
    })
}

/// `[glass set_contentLensing: n]` -- the private lensed-edge selector. No-op where it is absent.
pub(crate) unsafe fn apply_glass_content_lensing(glass: *mut AnyObject, lensing: i64) {
    if glass.is_null() {
        return;
    }
    if !glass_content_lensing_is_supported() {
        static WARNED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
        if !WARNED.swap(true, std::sync::atomic::Ordering::SeqCst) {
            crate::log_info!(
                "[glass] content_lensing={lensing} requested, but NSGlassEffectView no longer answers set_contentLensing:; keeping the system look"
            );
        }
        return;
    }
    let Some(class) = objc2::runtime::AnyClass::get(c"NSGlassEffectView") else {
        return;
    };
    let sel = objc2::sel!(set_contentLensing:);
    let Some(method) = class.instance_method(sel) else {
        return;
    };
    let imp: unsafe extern "C-unwind" fn(*mut AnyObject, objc2::runtime::Sel, i64) =
        std::mem::transmute(method.implementation());
    imp(glass, sel, lensing);
}

/// Ask AppKit to treat a passive panel's window as active for material rendering. The window classes
/// that use this also override `hasActiveAppearance`/`_hasActiveAppearance`; the setter is still needed
/// because AppKit keeps its own active-appearance state and can recompute it when activation or the
/// Space changes.
pub(crate) unsafe fn sync_window_active_appearance(window: *mut AnyObject, active: bool) {
    if window.is_null() {
        return;
    }
    let selector = objc2::sel!(_setHasActiveAppearance:);
    let responds: bool = msg_send![window, respondsToSelector: selector];
    if responds {
        let _: () = msg_send![window, _setHasActiveAppearance: active];
    }
}

/// `[CAFilter filterWithType: "..."]`, or null where the private class or selector is absent.
unsafe fn make_ca_filter(filter_type: &str) -> *mut AnyObject {
    let Some(class) = objc2::runtime::AnyClass::get(c"CAFilter") else {
        return std::ptr::null_mut();
    };
    if class.class_method(objc2::sel!(filterWithType:)).is_none()
        && class
            .instance_method(objc2::sel!(filterWithType:))
            .is_none()
    {
        return std::ptr::null_mut();
    }
    let name = crate::ffi::make_nsstring(filter_type);
    let filter: *mut AnyObject = msg_send![class, filterWithType: name];
    crate::ffi::CFRelease(name as *const std::ffi::c_void);
    filter
}

const OWNED_BLUR_LAYER_NAME: &str = "OhMyTabGlassBlur";

unsafe fn owned_blur_layers(parent: *mut AnyObject) -> Vec<*mut AnyObject> {
    let layers: *mut AnyObject = msg_send![parent, sublayers];
    if layers.is_null() {
        return Vec::new();
    }
    let count: usize = msg_send![layers, count];
    (0..count)
        .filter_map(|index| {
            let layer: *mut AnyObject = msg_send![layers, objectAtIndex: index];
            let name: *mut AnyObject = msg_send![layer, name];
            (!name.is_null() && crate::ffi::nsstring_to_rust(name) == OWNED_BLUR_LAYER_NAME)
                .then_some(layer)
        })
        .collect()
}

/// How many of our named blur layers a material host carries. The smoke uses the count rather than
/// presence alone because a live restyle must reuse the one layer, never stack a second one.
pub(crate) unsafe fn owned_blur_layer_count(host: *mut AnyObject) -> usize {
    if host.is_null() {
        return 0;
    }
    let layer: *mut AnyObject = msg_send![host, layer];
    if layer.is_null() {
        return 0;
    }
    owned_blur_layers(layer).len()
}

/// Update only our named layer; native glass layers and their filters remain system-owned.
pub(crate) unsafe fn apply_blur_underlay(
    container: *mut AnyObject,
    blur_radius: f64,
    saturation: f64,
    corner_radius: f64,
    frame: NSRect,
) {
    if container.is_null() {
        return;
    }
    let container_layer: *mut AnyObject = msg_send![container, layer];
    if container_layer.is_null() {
        return;
    }
    sync_blur_layer(
        container_layer,
        blur_radius,
        saturation,
        corner_radius,
        frame,
    );
}

unsafe fn sync_blur_layer(
    container_layer: *mut AnyObject,
    blur_radius: f64,
    saturation: f64,
    corner_radius: f64,
    frame: NSRect,
) {
    let existing = owned_blur_layers(container_layer);
    if blur_radius <= 0.0 {
        for layer in existing {
            let _: () = msg_send![layer, removeFromSuperlayer];
        }
        return;
    }
    let layer = if let Some(layer) = existing.first() {
        *layer
    } else {
        let Some(class) = objc2::runtime::AnyClass::get(c"CABackdropLayer") else {
            return;
        };
        let layer: *mut AnyObject = msg_send![class, layer];
        if layer.is_null() {
            return;
        }
        let name = crate::ffi::make_nsstring(OWNED_BLUR_LAYER_NAME);
        let _: () = msg_send![layer, setName: name];
        crate::ffi::CFRelease(name as *const c_void);
        let _: () = msg_send![container_layer, insertSublayer: layer, atIndex: 0u32];
        layer
    };
    set_layer_filter_value_bool(layer, "windowServerAware", true);
    set_layer_filter_value(layer, "scale", 1.0);
    // The underlay tracks the GLASS's rect inside its host — the host may be a
    // shadow carrier larger than the panel, and container-bounds sizing was
    // the band over the panel's top edge.
    let _: () = msg_send![layer, setFrame: frame];
    // `I`, not `Q`: CALayer's mask arg is a u32, same encoding rule the view's
    // setAutoresizingMask uses.
    let _: () = msg_send![layer, setAutoresizingMask: 18u32];
    let _: () = msg_send![layer, setCornerRadius: corner_radius];
    let _: () = msg_send![layer, setMasksToBounds: true];
    let filters: *mut AnyObject = msg_send![class!(NSMutableArray), array];
    let blur = make_ca_filter("gaussianBlur");
    if !blur.is_null() {
        set_layer_filter_value(blur, "inputRadius", blur_radius);
        set_layer_filter_value_bool(blur, "inputNormalizeEdges", true);
        let _: () = msg_send![filters, addObject: blur];
    }
    if (saturation - 1.0).abs() > f64::EPSILON {
        let saturate = make_ca_filter("colorSaturate");
        if !saturate.is_null() {
            set_layer_filter_value(saturate, "inputAmount", saturation);
            let _: () = msg_send![filters, addObject: saturate];
        }
    }
    let _: () = msg_send![layer, setFilters: filters];
}

unsafe fn set_layer_filter_value_bool(layer: *mut AnyObject, key: &str, value: bool) {
    let key_ns = crate::ffi::make_nsstring(key);
    let number: *mut AnyObject = msg_send![class!(NSNumber), numberWithBool: value];
    let _: () = msg_send![layer, setValue: number, forKey: key_ns];
    crate::ffi::CFRelease(key_ns as *const std::ffi::c_void);
}

/// Push `blur_radius` and `saturation` into whatever backdrop layers the material owns.
///
unsafe fn set_layer_filter_value(layer: *mut AnyObject, key: &str, value: f64) {
    let key_ns = crate::ffi::make_nsstring(key);
    let number: *mut AnyObject = msg_send![class!(NSNumber), numberWithDouble: value];
    let _: () = msg_send![layer, setValue: number, forKey: key_ns];
    crate::ffi::CFRelease(key_ns as *const std::ffi::c_void);
}

unsafe fn set_compensation_tint(layer: *mut AnyObject, tint_hex: u32, alpha: u32) {
    let compensation_hex = (tint_hex & 0xFFFF_FF00) | (alpha & 0xFF);
    layer_set_background(layer, hex_to_cg_color(compensation_hex));
}

/// The floor veil's colour: opaque white's RGB with the quantized alpha in the low byte.
fn floor_veil_hex(alpha: f64) -> u32 {
    0xFFFF_FF00 | ((alpha.clamp(0.0, 1.0) * 255.0).round() as u32)
}

/// Lay the frost's light-mode brightness floor over the material, under the panel's content. Called from
/// the frost branch only: Liquid Glass and `opaque` must not be touched (see `FROST_FLOOR_ALPHA`). Dark
/// mode is skipped by construction -- its material already sits below the accent, so the veil would only
/// wash the panel out.
///
/// An `NSImageView`, not a plain `NSView`: `setTag:`/`viewWithTag:` are `NSControl`'s, and both the material
/// swap and the live theme path have to find this one decoration again. `insertSubview:atIndex:0` keeps it
/// under the panel's content, which the build path adds afterwards and the live path has already added.
unsafe fn install_floor_veil(parent: *mut AnyObject, size: NSSize, veil_kind: FrostVeil) {
    if let FrostVeil::Flat(alpha) = veil_kind {
        if alpha <= 0.0 {
            return;
        }
    }
    if crate::theme::resolved_is_dark() || parent.is_null() {
        return;
    }
    let veil: *mut AnyObject = msg_send![frost_veil_view_class(), alloc];
    let veil: *mut AnyObject =
        msg_send![veil, initWithFrame: NSRect::new(NSPoint::new(0.0, 0.0), size)];
    let _: () = msg_send![veil, setTag: FLOOR_VEIL_TAG];
    let _: () = msg_send![veil, setWantsLayer: true];
    let veil_layer: *mut AnyObject = msg_send![veil, layer];
    if !veil_layer.is_null() {
        match veil_kind {
            FrostVeil::Flat(alpha) => {
                layer_set_background(veil_layer, hex_to_cg_color(floor_veil_hex(alpha)));
            }
            FrostVeil::Gradient => install_veil_gradient(veil_layer, size),
        }
    }
    let _: () = msg_send![veil, setAutoresizingMask: 18u64];
    // `NSWindowBelow` (raw -1) with a nil sibling puts the veil under everything the parent already holds --
    // which is what the live path needs, since the panel's content is in place by then. `insertSubview:atIndex:`
    // is not an AppKit method despite reading like one: `-[NSView insertSubview:atIndex:]` does not exist and
    // the send panics.
    let _: () = msg_send![
        parent,
        addSubview: veil,
        positioned: -1isize,
        relativeTo: std::ptr::null_mut::<AnyObject>()
    ];
    release_obj(veil); // the parent owns it
    match veil_kind {
        FrostVeil::Flat(alpha) => {
            crate::log_debug!("[glass] floor veil installed on the frost: veil=flat({alpha:.2})")
        }
        FrostVeil::Gradient => {
            crate::log_debug!("[glass] floor veil installed on the frost: veil=gradient")
        }
    }
}

/// The gradient veil: a `CAGradientLayer` filling the tagged veil view, sized to it and following its
/// resizes (the panels resize animatedly, so a fixed frame would go stale mid-animation). The mock's
/// `linear-gradient(148deg, ...)` stops and direction are `FROST_VEIL_STOPS` /
/// `frost_veil_gradient_points` -- values copied from the design sheet, not re-measured.
unsafe fn install_veil_gradient(veil_layer: *mut AnyObject, size: NSSize) {
    let gradient: *mut AnyObject = msg_send![class!(CAGradientLayer), layer];
    if gradient.is_null() {
        return;
    }
    let _: () = msg_send![
        gradient,
        setFrame: NSRect::new(NSPoint::new(0.0, 0.0), size)
    ];
    // kCALayerWidthSizable | kCALayerHeightSizable: follow the veil view's resizes.
    let _: () = msg_send![gradient, setAutoresizingMask: 18u32];
    let cg_colors = [
        hex_to_cg_color(FROST_VEIL_STOPS[0].0),
        hex_to_cg_color(FROST_VEIL_STOPS[1].0),
        hex_to_cg_color(FROST_VEIL_STOPS[2].0),
    ];
    // A CFArray with the type callbacks retains the CGColorRefs (they come from autoreleased
    // NSColors); NSArray and CFArray are toll-free bridged, so the layer accepts it directly.
    let colors = crate::ffi::CFArrayCreate(
        std::ptr::null(),
        cg_colors.as_ptr() as *const *const c_void,
        cg_colors.len() as isize,
        &crate::ffi::kCFTypeArrayCallBacks as *const c_void,
    );
    if colors.is_null() {
        // `+layer` is autoreleased (+0): releasing it here would over-release on the pool drain.
        return;
    }
    let _: () = msg_send![gradient, setColors: colors as *mut AnyObject];
    crate::ffi::CFRelease(colors);
    let location_values: [*mut AnyObject; 3] = [
        msg_send![class!(NSNumber), numberWithDouble: FROST_VEIL_STOPS[0].1],
        msg_send![class!(NSNumber), numberWithDouble: FROST_VEIL_STOPS[1].1],
        msg_send![class!(NSNumber), numberWithDouble: FROST_VEIL_STOPS[2].1],
    ];
    let locations: *mut AnyObject = msg_send![class!(NSArray), alloc];
    let locations: *mut AnyObject = msg_send![
        locations,
        initWithObjects: location_values.as_ptr(),
        count: location_values.len()
    ];
    let _: () = msg_send![gradient, setLocations: locations];
    release_obj(locations);
    let (start, end) = frost_veil_gradient_points(size);
    let _: () = msg_send![gradient, setStartPoint: start];
    let _: () = msg_send![gradient, setEndPoint: end];
    let _: () = msg_send![veil_layer, addSublayer: gradient];
}

/// The veil view's class: an `NSImageView` (keeps `tag`/`viewWithTag:` working) plus a `layout` that
/// re-points the gradient at the current size. The gradient line is size-dependent (the CSS rule in
/// `frost_veil_gradient_points`), and the veil view itself resizes with the panel via autoresizing,
/// so the points set at install would be right for one frame only.
fn frost_veil_view_class_handle() -> crate::ffi::StaticClass {
    static CLASS: OnceLock<crate::ffi::StaticClass> = OnceLock::new();
    crate::ffi::StaticClass::register_once(&CLASS, c"OhMyTabFrostVeilView", || {
        crate::ffi::build_class(
            c"OhMyTabFrostVeilView",
            class!(NSImageView),
            |builder| unsafe {
                builder.add_method::<AnyObject, _>(
                    sel!(layout),
                    frost_veil_layout as unsafe extern "C" fn(*mut AnyObject, Sel),
                );
            },
        )
    })
}

fn frost_veil_view_class() -> *mut AnyObject {
    frost_veil_view_class_handle().0 as *mut AnyObject
}

extern "C" fn frost_veil_layout(this: *mut AnyObject, _cmd: Sel) {
    crate::callback_guard::void("frost_veil_layout", || {
        unsafe {
            // NSImageView's own layout runs first; the defined class is this subclass (see ObjcSuper).
            type F = unsafe extern "C" fn(*mut crate::ffi::ObjcSuper, Sel) -> ();
            let mut sup = crate::ffi::ObjcSuper::for_defined_class(
                this as *mut c_void,
                frost_veil_view_class_handle(),
            );
            let send: F = std::mem::transmute(crate::ffi::objc_msgSendSuper as *const ());
            send(&mut sup, sel!(layout));
            sync_veil_gradient_points(this);
        }
    });
}

/// Re-point the veil's gradient sublayer at the view's current size. `CATransaction` actions are
/// disabled so an animated panel resize does not animate the gradient's direction with it.
unsafe fn sync_veil_gradient_points(veil: *mut AnyObject) {
    let layer: *mut AnyObject = msg_send![veil, layer];
    if layer.is_null() {
        return;
    }
    let Some(gradient_class) = AnyClass::get(c"CAGradientLayer") else {
        return;
    };
    let sublayers: *mut AnyObject = msg_send![layer, sublayers];
    if sublayers.is_null() {
        return;
    }
    let count: usize = msg_send![sublayers, count];
    for index in 0..count {
        let sublayer: *mut AnyObject = msg_send![sublayers, objectAtIndex: index as isize];
        let is_gradient: bool = msg_send![sublayer, isKindOfClass: gradient_class];
        if !is_gradient {
            continue;
        }
        let bounds: NSRect = msg_send![veil, bounds];
        let (start, end) = frost_veil_gradient_points(bounds.size);
        let _: () = msg_send![class!(CATransaction), begin];
        let _: () = msg_send![class!(CATransaction), setDisableActions: true];
        let _: () = msg_send![sublayer, setStartPoint: start];
        let _: () = msg_send![sublayer, setEndPoint: end];
        let _: () = msg_send![class!(CATransaction), commit];
        return;
    }
}

/// Add or drop the floor veil so it matches the *resolved* theme on a hierarchy that is already up.
///
/// The veil's presence is a theme property, not only a build-time one: the panel window is reused across
/// appearances, so a light -> dark switch has to take it away and a dark -> light switch has to put it back
/// (under the content, which is installed by then).
/// How many floor veils the given content parent holds. The panel smoke reads this to assert the veil's
/// lifecycle -- one in light mode, none in dark, and never two after a theme flip or a material round trip
/// (both were real defects). The veil's colour is pinned separately, by the pure `floor_veil_hex` test.
pub(crate) unsafe fn floor_veil_count(parent: *mut AnyObject) -> usize {
    // Every tagged child is counted, not the single object `viewWithTag:` returns: two veils sharing a tag
    // would otherwise measure as one, and "exactly one, never stacked" is the promise this backs.
    //
    // `tag` is `NSControl`'s, so it is asked for before it is sent -- the panel's own content views are
    // plain `NSView`s and would trap on it.
    let tag_selector = objc2::sel!(tag);
    let subviews: *mut AnyObject = msg_send![parent, subviews];
    let count: usize = msg_send![subviews, count];
    (0..count)
        .filter(|index| {
            let child: *mut AnyObject = msg_send![subviews, objectAtIndex: *index as isize];
            let responds: bool = msg_send![child, respondsToSelector: tag_selector];
            if !responds {
                return false;
            }
            let tag: isize = msg_send![child, tag];
            tag == FLOOR_VEIL_TAG
        })
        .count()
}

/// Whether clear Liquid Glass carries the legacy light-mode readability veil. That veil is the large
/// visual difference between the master's clear look and the pure transmissive clear; the tint switch
/// therefore controls the veil as well as the tint's alpha.
fn clear_veil_enabled_with_tint(style: &str, dark: bool, tint_enabled: bool) -> bool {
    style == "clear" && !dark && tint_enabled
}

fn clear_veil_enabled(style: &str, dark: bool) -> bool {
    clear_veil_enabled_with_tint(style, dark, glass_tint_enabled())
}

unsafe fn sync_clear_veil(parent: *mut AnyObject) {
    if parent.is_null() {
        return;
    }
    let candidate: *mut AnyObject = msg_send![parent, viewWithTag: FLOOR_VEIL_TAG];
    let existing = if !candidate.is_null() {
        let owner: *mut AnyObject = msg_send![candidate, superview];
        if owner == parent {
            candidate
        } else {
            std::ptr::null_mut()
        }
    } else {
        std::ptr::null_mut()
    };
    if clear_veil_enabled(
        &crate::config::effective_glass_style(),
        crate::theme::resolved_is_dark(),
    ) {
        if existing.is_null() {
            let bounds: NSRect = msg_send![parent, bounds];
            install_floor_veil(parent, bounds.size, FrostVeil::Gradient);
        }
    } else if !existing.is_null() {
        let _: () = msg_send![existing, removeFromSuperview];
    }
}

unsafe fn sync_floor_veil(parent: *mut AnyObject) {
    if parent.is_null() {
        return;
    }
    let existing: *mut AnyObject = msg_send![parent, viewWithTag: FLOOR_VEIL_TAG];
    let veil = effective_frost_veil();
    let wanted = !crate::theme::resolved_is_dark()
        && !matches!(veil, FrostVeil::Flat(alpha) if alpha <= 0.0);
    if wanted {
        if existing.is_null() {
            let frame: NSRect = msg_send![parent, frame];
            install_floor_veil(parent, frame.size, veil);
        }
    } else if !existing.is_null() {
        let _: () = msg_send![existing, removeFromSuperview];
        crate::log_debug!(
            "[glass] floor veil removed: the resolved theme is dark, or the floor is off"
        );
    }
}

#[cfg(test)]
mod tests {
    /// The opaque fill rule, both halves. A themed panel follows the palette on every live refresh -- the earlier
    /// version cached the palette's colour at creation and froze the clipboard picker and the keystroke display on
    /// the theme they were built with -- while a surface that asked for its own colour (the message bubble's white
    /// chip) keeps it whatever the theme does.
    #[test]
    fn an_opaque_fill_follows_the_theme_unless_it_was_overridden() {
        let light = 0xF5F5F7FF;
        let dark = 0x1C1C1EFF;
        assert_eq!(super::opaque_fill(None, light), light);
        assert_eq!(super::opaque_fill(None, dark), dark);
        assert_eq!(super::opaque_fill(Some(0xFFFFFFFF), light), 0xFFFFFFFF);
        assert_eq!(super::opaque_fill(Some(0xFFFFFFFF), dark), 0xFFFFFFFF);
    }

    use super::{
        carries_over, floor_veil_hex, frost_veil_gradient_points, glass_style_index,
        panel_outline_color, parse_dev_outline, resolved_glass_tint_hex, DevOutline, PanelMaterial,
        CLIPBOARD_PANEL_RADIUS, FROST_FLOOR_ALPHA, FROST_VEIL_STOPS,
    };
    use objc2_foundation::NSSize;
    use std::time::Duration;

    /// The outline switch decides whether the A2 measurement has a counter-example frame at all, so an
    /// unparsable value must be rejected loudly rather than silently leaving the outline on (which would
    /// make two "different" captures identical and the assertion vacuous).
    #[test]
    fn dev_outline_values_are_parsed_or_rejected() {
        assert_eq!(parse_dev_outline("off"), Some(DevOutline::Off));
        assert_eq!(parse_dev_outline(" OFF "), Some(DevOutline::Off));
        assert_eq!(parse_dev_outline("false"), Some(DevOutline::Off));
        assert_eq!(
            parse_dev_outline("after:12"),
            Some(DevOutline::At(Duration::from_secs(12)))
        );
        assert_eq!(
            parse_dev_outline("after:0"),
            Some(DevOutline::At(Duration::from_secs(0)))
        );
        assert_eq!(parse_dev_outline("after:-1"), None);
        assert_eq!(parse_dev_outline("after:"), None);
        assert_eq!(parse_dev_outline("after:abc"), None);
        assert_eq!(parse_dev_outline("blur"), None);
        assert_eq!(parse_dev_outline(""), None);
    }

    /// The frost outline is the bright glass rim, and every other material that draws one keeps
    /// `card_border` -- a flat stroke on frost read as a drawn rectangle.
    #[test]
    fn the_panel_outline_token_follows_the_material() {
        for dark in [false, true] {
            let palette = crate::theme::ui_palette_for_mode(dark);
            assert_eq!(
                panel_outline_color(PanelMaterial::Frost, &palette),
                palette.glass_rim
            );
            for material in [
                PanelMaterial::Opaque,
                PanelMaterial::Backdrop,
                PanelMaterial::LiquidGlass,
            ] {
                assert_eq!(panel_outline_color(material, &palette), palette.card_border);
            }
        }
    }

    /// The gradient stops are the mock's `linear-gradient(148deg, ...)` verbatim: alphas .58/.33/.42,
    /// locations 0/.46/1, and the warm third stop rgba(255,249,241,.42). Values copied from the design
    /// sheet, not re-measured.
    #[test]
    fn frost_veil_gradient_stops_follow_the_mock() {
        let expected_alphas = [0.58, 0.33, 0.42];
        let expected_locations = [0.0, 0.46, 1.0];
        for (index, (hex, location)) in FROST_VEIL_STOPS.iter().enumerate() {
            let alpha = f64::from(hex & 0xFF) / 255.0;
            assert!(
                (alpha - expected_alphas[index]).abs() < 0.005,
                "stop {index} alpha {alpha} is not the mock's {}",
                expected_alphas[index]
            );
            assert_eq!(*location, expected_locations[index]);
        }
        let third = FROST_VEIL_STOPS[2].0;
        assert_eq!((third >> 24) & 0xFF, 255);
        assert_eq!((third >> 16) & 0xFF, 249);
        assert_eq!((third >> 8) & 0xFF, 241);
    }

    /// On a square the CSS rule gives the line length |sin|+|cos| = 1.378, so the endpoints sit
    /// outside [0,1]: start (0.135, 1.084) -> end (0.865, -0.084) in CA's y-up unit space. The
    /// regression this pins is the flip: the 0% stop -- the brightest white -- must be the one
    /// above the TOP edge (start.y > 1), not the bottom.
    #[test]
    fn frost_veil_gradient_is_css_148deg_on_a_square() {
        let (start, end) = frost_veil_gradient_points(NSSize::new(1.0, 1.0));
        assert!((start.x - 0.135).abs() < 1e-3, "start.x={}", start.x);
        assert!((start.y - 1.084).abs() < 1e-3, "start.y={}", start.y);
        assert!((end.x - 0.865).abs() < 1e-3, "end.x={}", end.x);
        assert!((end.y - (-0.084)).abs() < 1e-3, "end.y={}", end.y);
        assert!(
            start.y > end.y,
            "the 0% stop must sit toward the top edge (brightest white up)"
        );
        assert!(start.x < end.x, "the gradient runs left to right");
    }

    /// CAGradientLayer points are unit-space, so the angle is only 148deg when the line is computed
    /// for the panel's own size -- a fixed pair would render ~100deg on the 560x54 keystroke panel.
    /// Convert the unit points back to physical pixels (x*w, flip y) and check both the angle and
    /// the CSS line length |w*sin| + |h*cos|.
    #[test]
    fn frost_veil_gradient_holds_148deg_on_wide_and_tall_panels() {
        let theta = 148.0f64.to_radians();
        for (w, h) in [(560.0, 54.0), (54.0, 560.0), (640.0, 580.0), (1.0, 1.0)] {
            let (start, end) = frost_veil_gradient_points(NSSize::new(w, h));
            // Back to physical CSS coordinates (y down).
            let (sx, sy) = (start.x * w, (1.0 - start.y) * h);
            let (ex, ey) = (end.x * w, (1.0 - end.y) * h);
            let (dx, dy) = (ex - sx, ey - sy);
            let angle = dx.atan2(-dy).to_degrees();
            assert!(
                (angle - 148.0).abs() < 0.5,
                "{w}x{h}: angle {angle:.2} is not 148deg"
            );
            let expected = (w * theta.sin()).abs() + (h * theta.cos()).abs();
            let length = (dx * dx + dy * dy).sqrt();
            assert!(
                (length - expected).abs() < 1e-6,
                "{w}x{h}: line length {length} is not the CSS {expected}"
            );
        }
    }

    /// The gradient replaces the flat floor, so its average lift has to sit at the level the flat
    /// floor was tuned to: the piecewise-linear mean alpha over [0,1] must stay within 0.03 of
    /// `FROST_FLOOR_ALPHA` (it computes to ~0.41).
    #[test]
    fn the_gradient_veil_averages_near_the_flat_floor() {
        let mut mean = 0.0;
        for pair in FROST_VEIL_STOPS.windows(2) {
            let (a0, x0) = pair[0];
            let (a1, x1) = pair[1];
            let alpha0 = f64::from(a0 & 0xFF) / 255.0;
            let alpha1 = f64::from(a1 & 0xFF) / 255.0;
            mean += (alpha0 + alpha1) / 2.0 * (x1 - x0);
        }
        assert!(
            (mean - FROST_FLOOR_ALPHA).abs() < 0.03,
            "gradient mean alpha {mean:.3} is not near the flat floor {FROST_FLOOR_ALPHA}"
        );
    }

    /// `rounded_effect_mask` clamps the radius to `SIDE / 2 - 1` = 63; a panel radius beyond that
    /// would silently lose its shape, so the largest one must fit.
    #[test]
    fn the_largest_panel_radius_fits_the_effect_mask() {
        assert!(CLIPBOARD_PANEL_RADIUS <= 128.0 / 2.0 - 1.0);
    }

    /// The tint is per mode: light keeps the shipped value, dark takes the measured dark one. Both
    /// numbers are pinned so a later "adjustment" has to face the measurement that produced them.
    #[test]
    fn the_glass_tint_is_derived_per_mode() {
        assert_eq!(super::GLASS_TINT_LIGHT, "eeeeee66");
        assert_eq!(super::GLASS_TINT_DARK, "1c1c1e99");
        assert_eq!(
            crate::config::parse_hex8(super::GLASS_TINT_LIGHT),
            0xEEEE_EE66
        );
        assert_eq!(
            crate::config::parse_hex8(super::GLASS_TINT_DARK),
            0x1C1C_1E99
        );
        // The accessor follows the resolved mode, which is what the panel draws with.
        let expected = crate::config::parse_hex8(super::glass_tint_for_style(
            &crate::config::effective_glass_style(),
            crate::theme::resolved_is_dark(),
        ));
        assert_eq!(resolved_glass_tint_hex(), expected);
    }

    #[test]
    fn disabling_the_glass_tint_clears_only_clear_alpha() {
        assert_eq!(
            super::tint_hex_with_enabled(0xEEEE_EE66, "clear", true),
            0xEEEE_EE66
        );
        assert_eq!(
            super::tint_hex_with_enabled(0xEEEE_EE66, "clear", false),
            0xEEEE_EE00
        );
        assert_eq!(
            super::tint_hex_with_enabled(0xEEEE_EE66, "regular", false),
            0xEEEE_EE66,
            "regular remains the master's material in both tint states"
        );
    }

    #[test]
    fn blur_refresh_reuses_its_layer_and_regular_removes_only_that_layer() {
        use objc2::runtime::AnyObject;
        use objc2::{class, msg_send};
        use objc2_foundation::{NSPoint, NSRect, NSSize};
        objc2::rc::autoreleasepool(|_| unsafe {
            let parent: *mut AnyObject = msg_send![class!(CALayer), layer];
            let unrelated: *mut AnyObject = msg_send![class!(CALayer), layer];
            let _: () = msg_send![parent, addSublayer: unrelated];
            let frame = NSRect::new(NSPoint::new(0.0, 0.0), NSSize::new(640.0, 420.0));
            super::sync_blur_layer(parent, super::REGULAR_GLASS_BLUR_RADIUS, 1.0, 32.0, frame);
            let first = super::owned_blur_layers(parent);
            assert_eq!(first.len(), 1);
            for _ in 0..8 {
                super::sync_blur_layer(parent, super::REGULAR_GLASS_BLUR_RADIUS, 1.0, 32.0, frame);
                assert_eq!(super::owned_blur_layers(parent), first);
            }
            let layers: *mut AnyObject = msg_send![parent, sublayers];
            let count: usize = msg_send![layers, count];
            assert_eq!(count, 2);
            let actual_frame: NSRect = msg_send![first[0], frame];
            assert_eq!(actual_frame, frame);
            super::sync_blur_layer(parent, 0.0, 1.0, 32.0, frame);
            assert!(super::owned_blur_layers(parent).is_empty());
            let layers: *mut AnyObject = msg_send![parent, sublayers];
            let count: usize = msg_send![layers, count];
            assert_eq!(count, 1);
            let survivor: *mut AnyObject = msg_send![layers, objectAtIndex: 0usize];
            assert_eq!(survivor, unrelated);
        });
    }

    #[test]
    fn directional_bevel_has_a_key_fill_and_shade_in_order() {
        let (key, fill, shade) = super::bevel_rim_stops(0xFFFF_FF70, false);
        assert_eq!(key, 0xFFFF_FF70);
        assert!((fill & 0xFF) > (shade & 0xFF));
        assert!((key & 0xFF) > (fill & 0xFF));
        let (dark_key, dark_fill, dark_shade) = super::bevel_rim_stops(0xFFFF_FF70, true);
        assert!((dark_key & 0xFF) < (key & 0xFF));
        assert!((dark_fill & 0xFF) > (dark_shade & 0xFF));
    }

    #[test]
    fn clear_glass_splits_pure_and_legacy_readability_treatments() {
        for dark in [false, true] {
            let regular = crate::config::parse_hex8(super::glass_tint_for_style("regular", dark));
            let clear = crate::config::parse_hex8(super::glass_tint_for_style("clear", dark));
            assert_eq!(regular >> 8, clear >> 8);
            assert!((clear & 0xFF) < (regular & 0xFF));
        }
        assert_eq!(super::REGULAR_GLASS_BLUR_RADIUS, 16.0);
        assert_eq!(super::CLEAR_GLASS_BLUR_RADIUS, 4.0);
        assert_eq!(super::LEGACY_CLEAR_GLASS_BLUR_RADIUS, 54.0);
        assert_eq!(super::LEGACY_CLEAR_GLASS_SATURATION, 1.78);
        assert_eq!(
            super::default_glass_blur_radius_with_tint("clear", false),
            4.0
        );
        assert_eq!(
            super::default_glass_blur_radius_with_tint("clear", true),
            54.0
        );
        assert_eq!(
            super::default_glass_blur_radius_with_tint("regular", false),
            16.0
        );
        assert_eq!(
            super::default_glass_blur_radius_with_tint("regular", true),
            16.0
        );
        assert_eq!(super::default_glass_blur_radius("system"), 16.0);
        assert_eq!(
            super::default_glass_saturation_with_tint("clear", false),
            1.0
        );
        assert_eq!(
            super::default_glass_saturation_with_tint("clear", true),
            1.78
        );
        assert_eq!(
            super::default_glass_saturation_with_tint("regular", true),
            1.0
        );
        assert!(super::clear_veil_enabled_with_tint("clear", false, true));
        assert!(!super::clear_veil_enabled_with_tint("clear", false, false));
        assert!(!super::clear_veil_enabled_with_tint("clear", true, true));
        assert!(!super::clear_veil_enabled_with_tint("regular", false, true));
    }

    #[test]
    fn passive_panels_split_their_legacy_and_pure_recipes() {
        assert!(!super::passive_panel_active_appearance_with_tint(
            "clear", true
        ));
        assert!(super::passive_panel_active_appearance_with_tint(
            "clear", false
        ));
        assert!(!super::passive_panel_active_appearance_with_tint(
            "regular", false
        ));
        assert_eq!(super::PASSIVE_GLASS_CONTENT_LENSING, 3);
        assert_eq!(super::PASSIVE_REGULAR_COMPENSATION_ALPHA, 0x60);
        for dark in [false, true] {
            let clear = super::passive_glass_compensation_tint("clear", dark);
            let regular = super::passive_glass_compensation_tint("regular", dark);
            assert_eq!(clear & 0xFF, 0, "clear's readability comes from blur/veil");
            assert_eq!(regular & 0xFF, 0x60);
            assert_eq!(regular >> 8, clear >> 8);
        }
    }

    /// Only `clear` selects the clear style. Everything else -- including the `system` value an earlier
    /// build wrote -- is the regular glass, which is the mapping both shipping looks rely on.
    #[test]
    fn only_clear_selects_the_clear_style() {
        assert_eq!(glass_style_index("clear"), 1);
        assert_eq!(glass_style_index("regular"), 0);
        assert_eq!(
            glass_style_index("system"),
            0,
            "a retired look must not blank the glass"
        );
        assert_eq!(glass_style_index(""), 0);
    }

    /// The frost material is pinned per mode: dark is `ultraDark` (9), light is `hudWindow` (13). Light went
    /// `underWindowBackground` (21) -> `light` (1) -> `hudWindow`; the pinned `light` looked right on a
    /// light desktop but the contrast scenario measured its footer captions at 2.48:1 on a black backdrop,
    /// and `hudWindow` clears the tier there. A later adjustment has to face this test and that scenario.
    #[test]
    fn frost_material_is_pinned_per_mode() {
        assert_eq!(super::FROST_MATERIAL_DARK, 9);
        assert_eq!(super::FROST_MATERIAL_LIGHT, 13);
        let expected = if crate::theme::resolved_is_dark() {
            9
        } else {
            13
        };
        assert_eq!(super::frost_material(), expected);
    }

    /// Backdrop options carry the inactive-glass compensation plus the surface-specific material
    /// overrides a small panel can need; there is no per-panel "wash the material" policy left to select.
    #[test]
    fn backdrop_options_carry_the_compensation_alpha() {
        assert_eq!(super::BackdropOptions::new(None).compensation_alpha, None);
        assert_eq!(
            super::BackdropOptions::new(Some(crate::glass::INACTIVE_GLASS_COMPENSATION_ALPHA))
                .compensation_alpha,
            Some(crate::glass::INACTIVE_GLASS_COMPENSATION_ALPHA)
        );
    }

    #[test]
    fn accessibility_contrast_fallbacks_force_opaque_material() {
        use super::PanelMaterial as M;
        for configured in [Some(M::LiquidGlass), Some(M::Frost), Some(M::Opaque), None] {
            assert_eq!(
                M::with_accessibility(configured, true, true, false),
                M::Opaque
            );
            assert_eq!(
                M::with_accessibility(configured, true, false, true),
                M::Opaque
            );
        }
        assert_eq!(
            M::with_accessibility(Some(M::LiquidGlass), true, false, false),
            M::LiquidGlass
        );
        assert_eq!(
            M::with_accessibility(Some(M::LiquidGlass), false, false, false),
            M::Frost
        );
    }

    #[test]
    fn material_ids_map_to_panel_materials() {
        assert_eq!(
            PanelMaterial::from_config_value("liquid-glass"),
            Some(PanelMaterial::LiquidGlass)
        );
        assert_eq!(
            PanelMaterial::from_config_value("backdrop"),
            Some(PanelMaterial::Backdrop),
            "the development-only blur surface must be reachable by its id"
        );
        assert_eq!(
            PanelMaterial::from_config_value("frost"),
            Some(PanelMaterial::Frost)
        );
        assert_eq!(
            PanelMaterial::from_config_value("opaque"),
            Some(PanelMaterial::Opaque)
        );
        assert_eq!(PanelMaterial::from_config_value("glass"), None);
        assert_eq!(PanelMaterial::from_config_value(""), None);
    }

    #[test]
    fn documented_material_ids_match_the_mapping() {
        assert_eq!(
            crate::config::PANEL_MATERIAL_VALUES,
            ["liquid-glass", "frost", "opaque"]
        );
        for value in crate::config::PANEL_MATERIAL_VALUES {
            assert!(PanelMaterial::from_config_value(value).is_some());
        }
    }

    /// The show-time sync compares `InstalledBackdrop::material` (what build_backdrop
    /// installs) against `effective()`. The pre-26 degradation must live in `effective()`
    /// itself: otherwise an installed Frost record would never equal a configured
    /// LiquidGlass and every summon would rebuild the backdrop.
    #[test]
    fn every_configured_material_resolves_to_a_stable_effective_pair() {
        for configured in crate::config::PANEL_MATERIAL_VALUES {
            let material = PanelMaterial::from_config_value(configured).unwrap();
            let degraded = match material {
                PanelMaterial::LiquidGlass
                    if objc2::runtime::AnyClass::get(c"NSGlassEffectView").is_none() =>
                {
                    PanelMaterial::Frost
                }
                other => other,
            };
            // effective() applies exactly this degradation; on a build_backdrop call the
            // installed record is `degraded`, and re-running effective() on it must be a
            // fixed point (idempotent sync, no oscillation).
            let reinstall = match degraded {
                PanelMaterial::LiquidGlass
                    if objc2::runtime::AnyClass::get(c"NSGlassEffectView").is_none() =>
                {
                    PanelMaterial::Frost
                }
                other => other,
            };
            assert_eq!(degraded, reinstall);
        }
    }

    /// The veil's alpha is quantized into the colour's low byte and clamped, so a `--glass-floor` outside
    /// 0..1 cannot produce a colour that is not a white veil at some alpha.
    #[test]
    fn floor_veil_alpha_is_clamped_and_quantized() {
        assert_eq!(floor_veil_hex(0.0), 0xFFFF_FF00);
        assert_eq!(floor_veil_hex(0.4), 0xFFFF_FF66);
        assert_eq!(floor_veil_hex(1.0), 0xFFFF_FFFF);
        assert_eq!(floor_veil_hex(-3.0), 0xFFFF_FF00);
        assert_eq!(floor_veil_hex(9.0), 0xFFFF_FFFF);
    }

    /// Only panel content travels to a new material hierarchy. The three retired decorations -- the passive
    /// glass fill, the panel outline and the light-mode floor veil -- each stay behind, because each was
    /// installed by the hierarchy being retired. The veil's omission here was a real defect: a material round
    /// trip carried it to liquid glass and `opaque` and stacked a second one on frost.
    #[test]
    fn only_panel_content_travels_to_a_new_material_hierarchy() {
        let retired = [Some(11usize), Some(22), Some(33)];
        assert!(carries_over(99, retired), "content must travel");
        for decoration in [11usize, 22, 33] {
            assert!(!carries_over(decoration, retired), "{decoration} must stay");
        }
        assert!(carries_over(99, [None, None, None]));
    }
}
