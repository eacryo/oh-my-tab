//! The clipboard subsystem's smoke mode: every `--smoke-*` launch runs in it, so a smoke
//! process never reads the developer's keychain or touches their real history. History file,
//! image cache and purge markers are redirected to a process-scoped temporary directory.

use super::*;

/// Smoke mode (every `--smoke-*` launch): the history file and the image cache are redirected
/// to a process-scoped temporary directory and the master key is the fixed test key, never the
/// login keychain (`cfg!(test)` is off in the real binary, so this is the only isolation
/// available there).
pub(super) static SMOKE_MODE: AtomicBool = AtomicBool::new(false);

/// Enable smoke mode (called at the top of `run` for every `--smoke-*` launch, before anything
/// can read the config, the storage or the keychain).
pub(crate) fn set_smoke_mode() {
    SMOKE_MODE.store(true, Ordering::SeqCst);
}

/// The (tag, top offset) of every filter row in the options popover, read from the live view tree.
/// The view tree is the source of truth: a row list the module keeps could agree with itself while
/// the rows the user sees are ordered differently.
unsafe fn popover_filter_rows(popover: *mut AnyObject) -> Vec<(isize, f64)> {
    let mut rows = Vec::new();
    let subviews: *mut AnyObject = msg_send![popover, subviews];
    let count: usize = msg_send![subviews, count];
    for index in 0..count {
        let view: *mut AnyObject = msg_send![subviews, objectAtIndex: index as isize];
        let responds: bool = msg_send![view, respondsToSelector: sel!(action)];
        if !responds {
            continue;
        }
        let action: Sel = msg_send![view, action];
        if action != sel!(popoverFilterSelected:) {
            continue;
        }
        let tag: isize = msg_send![view, tag];
        let frame: NSRect = msg_send![view, frame];
        let children: *mut AnyObject = msg_send![view, subviews];
        let decoration: *mut AnyObject = msg_send![children, lastObject];
        assert!(!decoration.is_null(), "menu rows need column content");
        let hit: *mut AnyObject = msg_send![decoration, hitTest: NSPoint::new(12.0, 12.0)];
        assert!(hit.is_null(), "menu decoration must preserve row clicks");
        let columns: *mut AnyObject = msg_send![decoration, subviews];
        let column_count: usize = msg_send![columns, count];
        assert!(
            column_count >= 3,
            "symbol, label and count must be independent views"
        );
        let label: *mut AnyObject = msg_send![columns, objectAtIndex: 1usize];
        let counter: *mut AnyObject = msg_send![columns, objectAtIndex: 2usize];
        let palette = clipboard_palette();
        let label_color: *mut AnyObject = msg_send![label, textColor];
        let counter_color: *mut AnyObject = msg_send![counter, textColor];
        let expected_label =
            crate::glass::panel_ink(palette.primary_text, crate::glass::PanelInk::Primary);
        let expected_counter =
            crate::glass::panel_ink(popover_muted(palette), crate::glass::PanelInk::Secondary);
        let label_matches: bool = msg_send![label_color, isEqual: expected_label];
        let counter_matches: bool = msg_send![counter_color, isEqual: expected_counter];
        assert!(
            label_matches,
            "menu labels must follow the panel material's primary ink"
        );
        assert!(
            counter_matches,
            "menu counts must follow the panel material's secondary ink"
        );
        let label_frame: NSRect = msg_send![label, frame];
        let counter_frame: NSRect = msg_send![counter, frame];
        assert!(label_frame.origin.x + label_frame.size.width <= counter_frame.origin.x);
        let alignment: isize = msg_send![counter, alignment];
        assert_eq!(alignment, 2, "menu counts must align to the trailing edge");
        rows.push((tag, frame.origin.y));
    }
    rows.sort_by_key(|row| row.0);
    rows
}

/// How many date-heading clear buttons the list container holds; the design places clearing in
/// the options menu.
unsafe fn date_heading_clear_button_count(container: *mut AnyObject) -> usize {
    let subviews: *mut AnyObject = msg_send![container, subviews];
    let count: usize = msg_send![subviews, count];
    let mut buttons = 0;
    for index in 0..count {
        let view: *mut AnyObject = msg_send![subviews, objectAtIndex: index as isize];
        let responds: bool = msg_send![view, respondsToSelector: sel!(action)];
        if !responds {
            continue;
        }
        let action: Sel = msg_send![view, action];
        if action == sel!(clearDayGroup:) {
            buttons += 1;
        }
    }
    buttons
}

/// The tags of every QR badge currently materialized in the row container. Counting the live
/// view tree (rather than the row bookkeeping) is the regression check for duplicated or stale
/// badges: a badge that escaped row teardown is still visible here.
unsafe fn barcode_badge_tags(container: *mut AnyObject) -> Vec<isize> {
    let subviews: *mut AnyObject = msg_send![container, subviews];
    let count: usize = msg_send![subviews, count];
    let mut tags = Vec::new();
    for index in 0..count {
        let view: *mut AnyObject = msg_send![subviews, objectAtIndex: index as isize];
        let responds: bool = msg_send![view, respondsToSelector: sel!(action)];
        if !responds {
            continue;
        }
        let action: Sel = msg_send![view, action];
        if action == sel!(showBarcodeDetails:) {
            tags.push(msg_send![view, tag]);
        }
    }
    tags
}

/// Detail and list belong to the same visible panel. Read their actual AppKit ownership and
/// frames so the smoke catches a detached detail or a desktop layout that hides the list.
unsafe fn assert_detail_uses_picker_panel() {
    let picker = (*PICKER_WINDOW.lock().unwrap())
        .expect("an open detail requires the picker window")
        .0;
    let parent = (*PICKER_CONTENT_PARENT.lock().unwrap())
        .expect("the picker must have a content parent")
        .0;
    let detail = (*DETAIL_CONTENT.lock().unwrap())
        .expect("an open detail requires its content view")
        .0;
    let detail_parent: *mut AnyObject = msg_send![detail, superview];
    let detail_window: *mut AnyObject = msg_send![detail, window];
    let hidden: bool = msg_send![detail, isHiddenOrHasHiddenAncestor];
    assert_eq!(
        detail_parent, parent,
        "detail must be inside picker content"
    );
    assert_eq!(detail_window, picker, "detail must share the picker window");
    assert!(!hidden, "open detail content must be visible");
    if let Some(legacy_window) = (*DETAIL_WINDOW.lock().unwrap()).map(|window| window.0) {
        let visible: bool = msg_send![legacy_window, isVisible];
        assert!(!visible, "detail must not create a second visible window");
    }
    let bounds: NSRect = msg_send![parent, bounds];
    let frame: NSRect = msg_send![detail, frame];
    assert!(
        frame.size.width > 0.0
            && frame.size.height > 0.0
            && frame.origin.x >= -0.5
            && frame.origin.y >= -0.5
            && frame.origin.x + frame.size.width <= bounds.size.width + 0.5
            && frame.origin.y + frame.size.height <= bounds.size.height + 0.5,
        "detail must fit inside picker content: detail {frame:?}, parent {bounds:?}"
    );
    assert!(
        (bounds.size.width - super::picker::picker_panel_width()).abs() <= 0.5,
        "the live panel width must describe its actual content"
    );
    let detail_bounds: NSRect = msg_send![detail, bounds];
    {
        let scroll = (*DETAIL_SCROLL_VIEW.lock().unwrap())
            .expect("an open detail must install its scroll view on the first open")
            .0;
        let scroll_frame: NSRect = msg_send![scroll, frame];
        let scroll_bounds: NSRect = msg_send![scroll, bounds];
        let clip: *mut AnyObject = msg_send![scroll, contentView];
        let clip_bounds: NSRect = msg_send![clip, bounds];
        let document: *mut AnyObject = msg_send![scroll, documentView];
        assert!(
            !document.is_null(),
            "detail scroll view must have a document"
        );
        let document_flipped: bool = msg_send![document, isFlipped];
        assert!(
            document_flipped,
            "detail document must place text and metadata from its top edge"
        );
        let document_frame: NSRect = msg_send![document, frame];
        let document_visible: NSRect = msg_send![document, visibleRect];
        let text_geometry = (*DETAIL_TEXT_VIEW.lock().unwrap()).map(|text| {
            let text_frame: NSRect = msg_send![text.0, frame];
            let text_visible: NSRect = msg_send![text.0, visibleRect];
            (text_frame, text_visible)
        });
        let geometry = format!(
            "content frame={frame:?} bounds={detail_bounds:?}; scroll frame={scroll_frame:?} bounds={scroll_bounds:?}; clip bounds={clip_bounds:?}; document frame={document_frame:?} visible={document_visible:?}; text={text_geometry:?}"
        );
        assert!(
            (detail_bounds.size.width - frame.size.width).abs() <= 0.5
                && (detail_bounds.size.height - frame.size.height).abs() <= 0.5,
            "reparented detail must use its current viewport size: {geometry}"
        );
        assert!(
            scroll_frame.size.width > 0.0
                && scroll_frame.size.height > 0.0
                && scroll_frame.origin.x >= detail_bounds.origin.x - 0.5
                && scroll_frame.origin.y >= detail_bounds.origin.y - 0.5
                && scroll_frame.origin.x + scroll_frame.size.width
                    <= detail_bounds.origin.x + detail_bounds.size.width + 0.5
                && scroll_frame.origin.y + scroll_frame.size.height
                    <= detail_bounds.origin.y + detail_bounds.size.height + 0.5,
            "detail scroll viewport must remain positive and fit its parent on the first open: {geometry}"
        );
        assert!(
            document_visible.size.width > 0.0 && document_visible.size.height > 0.0,
            "detail document must intersect the visible viewport: {geometry}"
        );
        if let Some((_, text_visible)) = text_geometry {
            assert!(
                text_visible.size.width > 0.0 && text_visible.size.height > 0.0,
                "detail text must intersect the visible viewport at open: {geometry}"
            );
        }
    }
    if !super::picker::picker_shows_detail_in_pane() {
        let scroll = (*SCROLL_VIEW.lock().unwrap())
            .expect("desktop detail must retain the list scroll view")
            .0;
        let list_window: *mut AnyObject = msg_send![scroll, window];
        let list_hidden: bool = msg_send![scroll, isHiddenOrHasHiddenAncestor];
        let list_frame: NSRect = msg_send![scroll, frame];
        assert_eq!(
            list_window, picker,
            "desktop list must remain in the picker"
        );
        assert!(!list_hidden, "desktop detail must keep the list visible");
        assert!(
            (super::picker::picker_list_width() - 340.0).abs() <= 0.5,
            "desktop detail must use the design's compact list column"
        );
        assert!(
            list_frame.origin.x + list_frame.size.width <= frame.origin.x + 0.5,
            "list and detail columns must not overlap: list {list_frame:?}, detail {frame:?}"
        );
        assert!(
            (frame.origin.x + frame.size.width - bounds.size.width).abs() <= 0.5,
            "desktop detail must extend to the panel's right edge"
        );
    }
}

/// Cache a transparent view's first text line and count painted pixels. The empty-view
/// counterexample below prevents the panel material from being mistaken for visible text.
unsafe fn detail_text_ink_pixels(view: *mut AnyObject) -> usize {
    let bounds: NSRect = msg_send![view, bounds];
    let rect = NSRect::new(
        bounds.origin,
        NSSize::new(bounds.size.width.min(300.0), bounds.size.height.min(40.0)),
    );
    let bitmap: *mut AnyObject = msg_send![view, bitmapImageRepForCachingDisplayInRect: rect];
    assert!(
        !bitmap.is_null(),
        "detail text must support display caching"
    );
    let width: usize = msg_send![bitmap, pixelsWide];
    let height: usize = msg_send![bitmap, pixelsHigh];
    let bytes_per_row: usize = msg_send![bitmap, bytesPerRow];
    let data: *mut u8 = msg_send![bitmap, bitmapData];
    assert!(!data.is_null(), "cached detail bitmap must have pixels");
    std::ptr::write_bytes(data, 0, bytes_per_row * height);
    let _: () = msg_send![view, cacheDisplayInRect: rect, toBitmapImageRep: bitmap];
    let mut painted = 0;
    for y in 0..height {
        for x in 0..width {
            let color: *mut AnyObject = msg_send![bitmap, colorAtX: x, y: y];
            if !color.is_null() {
                let alpha: f64 = msg_send![color, alphaComponent];
                painted += usize::from(alpha > 0.1);
            }
        }
    }
    painted
}

unsafe fn assert_short_detail_text_paints(text: *mut AnyObject) {
    let bounds: NSRect = msg_send![text, bounds];
    let blank: *mut AnyObject = msg_send![class!(NSTextView), alloc];
    let blank: *mut AnyObject = msg_send![blank, initWithFrame: bounds];
    let _: () = msg_send![blank, setDrawsBackground: false];
    let blank_ink = detail_text_ink_pixels(blank);
    release_obj(blank);
    let text_ink = detail_text_ink_pixels(text);
    assert_eq!(
        blank_ink, 0,
        "empty transparent text view must paint no ink"
    );
    assert!(
        text_ink > 20,
        "short detail text must actually paint glyphs, found {text_ink} ink pixels"
    );
}

/// --smoke-clipboard entry (called on the main thread): inject two entries, then show/hide
/// the picker twice to exercise rebuild_rows' row-cleanup path -- the site of a double-release
/// UAF that once segfaulted on the second summon. Returns true on success; a crash is a failure.
pub(crate) fn smoke_runner() -> bool {
    // Set by the drag section when a check it owns could not be decided (see the note there).
    // An 8x8 solid PNG shared by the image entry and the lazy detail preview. Deliberately
    // NOT the 1x1 transparent PNG: that one fails TIFFRepresentation re-encoding
    // (CGImageDestinationFinalize), so the detail-preview generate-and-cache branch would
    // never be exercised.
    const TINY_PNG: &[u8] = &[
        0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A, 0x00, 0x00, 0x00, 0x0D, 0x49, 0x48, 0x44,
        0x52, 0x00, 0x00, 0x00, 0x08, 0x00, 0x00, 0x00, 0x08, 0x08, 0x02, 0x00, 0x00, 0x00, 0x4B,
        0x6D, 0x29, 0xDC, 0x00, 0x00, 0x00, 0x11, 0x49, 0x44, 0x41, 0x54, 0x78, 0x9C, 0x63, 0x38,
        0xA1, 0xA1, 0x81, 0x15, 0x31, 0x0C, 0x2D, 0x09, 0x00, 0x82, 0x5D, 0x46, 0x01, 0x6A, 0x8D,
        0x16, 0x6B, 0x00, 0x00, 0x00, 0x00, 0x49, 0x45, 0x4E, 0x44, 0xAE, 0x42, 0x60, 0x82,
    ];
    let tiny_hash = fnv1a64(TINY_PNG);
    let tiny_image_entry = |barcode_payloads: Option<Vec<String>>| ImageEntry {
        uti: NSPASTEBOARD_TYPE_PNG.to_string(),
        hash: tiny_hash,
        data_path: clip_image_path(tiny_hash),
        preview_png: Arc::new(TINY_PNG.to_vec()),
        source_path: None,
        barcode_payloads,
    };
    {
        let mut hist = CLIP_HISTORY.lock().unwrap();
        // Inject 12 entries: more than the visible rows (10), covering the scroll-document
        // (NSScrollView) path.
        for i in 0..12 {
            record_text(
                &mut hist,
                &format!("smoke entry {i:02}"),
                "Ghostty",
                "com.mitchellh.ghostty",
                50,
            );
        }
        record_text(
            &mut hist,
            "apple pie recipe",
            "Safari",
            "com.apple.Safari",
            50,
        );
        record_text(&mut hist, "banana bread", "Chrome", "com.google.Chrome", 50);
        // A source-less entry: the header shows "unknown source", no icon.
        record_text(&mut hist, "legacy entry without a source", "", "", 50);
        // Long code next to the newest image means Down after opening the image reaches a
        // genuinely overflowing soft-wrapped detail, covering custom wrapping, full TextKit
        // layout, the native scroller, top reset, and rubber-band state at both endpoints.
        record_text(
            &mut hist,
            &"fn detail_scrolling_regression() { let result = service.fetch(first_argument, second_argument) && enabled; }\n".repeat(200),
            "TextEdit",
            "com.apple.TextEdit",
            50,
        );
        // An image entry: written into the cache dir and referenced, covering the thumbnail
        // render/cleanup paths.
        let _ = cache_write_image(tiny_hash, TINY_PNG);
        let tiny = tiny_image_entry(Some(vec!["https://example.com/qr-smoke".to_string()]));
        record_image(&mut hist, &tiny, "Safari", "com.apple.Safari", 50);
        // Re-copying the same image: the content-hash dedup keeps the history from growing
        // (exercises image dedup).
        let before = hist.len();
        record_image(&mut hist, &tiny, "Safari", "com.apple.Safari", 50);
        assert_eq!(hist.len(), before, "same image must dedup");
    }
    show_picker();
    hide_picker();
    // Second show: rebuild_rows removes the old rows first (the former UAF path). The QR badge
    // count is read from the live container, so a badge left behind by row cleanup would be a
    // visible duplicate here rather than an invisible bookkeeping mismatch.
    show_picker();
    unsafe {
        let container = (*PICKER_CONTAINER.lock().unwrap())
            .expect("picker container")
            .0;
        assert_eq!(
            barcode_badge_tags(container),
            vec![0],
            "exactly one QR badge must survive a hide/show rebuild"
        );
        *CLIP_FILTER.lock().unwrap() = ClipFilter::Image;
        rebuild_rows();
        assert_eq!(
            barcode_badge_tags(container),
            vec![0],
            "filtering to images must rebuild exactly one QR badge"
        );
        *CLIP_FILTER.lock().unwrap() = ClipFilter::All;
        rebuild_rows();
        assert_eq!(
            barcode_badge_tags(container),
            vec![0],
            "restoring the unfiltered list must not duplicate the QR badge"
        );
        let window = (*PICKER_WINDOW.lock().unwrap()).expect("picker window after show");
        let original_frame = crate::glass::panel_frame_of(window.0);
        let original_appearance = CONFIG.read().unwrap().appearance.clone();
        crate::glass::set_panel_frame(
            window.0,
            NSRect::new(NSPoint::new(137.0, 113.0), original_frame.size),
            false,
        );
        for style in ["regular", "clear"] {
            CONFIG.write().unwrap().appearance.glass_style = style.into();
            for material in ["frost", "opaque", "liquid-glass"] {
                CONFIG.write().unwrap().appearance.panel_material = material.into();
                detail::apply_backdrop_material();
            }
            let backdrop =
                (*PICKER_BACKDROP.lock().unwrap()).expect("picker after material round trip");
            if let Some(glass) = backdrop.glass {
                let glass_frame: NSRect = msg_send![glass.0, frame];
                let host = backdrop.material_root.expect("glass material host");
                let host_bounds: NSRect = msg_send![host.0, bounds];
                assert_eq!(
                    glass_frame.origin,
                    NSPoint::new(0.0, 0.0),
                    "{style}: screen coordinates must not leak into the hosted glass"
                );
                assert_eq!(
                    glass_frame.size, host_bounds.size,
                    "{style}: hosted glass must fill the material after a round trip"
                );
            }
        }
        {
            let mut config = CONFIG.write().unwrap();
            config.appearance.glass_style = original_appearance.glass_style;
            config.appearance.panel_material = original_appearance.panel_material;
        }
        detail::apply_backdrop_material();
        crate::glass::set_panel_frame(window.0, original_frame, false);
    }
    // The panel's outline is a decoration over the whole panel, so it has two ways to be wrong that no
    // token comparison would catch: absent (or present) against its own switch, and swallowing the
    // panel's input. Both are asserted here on the real view tree, including the `--panel-outline=off`
    // launch, where "no outline" must be what the switch produced rather than a silent install failure.
    unsafe {
        let backdrop = (*PICKER_BACKDROP.lock().unwrap())
            .expect("the picker's backdrop exists once the picker has been shown");
        if let Some(glass) = backdrop.glass {
            let expected =
                || crate::glass::glass_style_index(&crate::config::effective_glass_style());
            let installed: i64 = msg_send![glass.0, style];
            assert_eq!(
                installed,
                expected(),
                "initial picker style must follow settings"
            );
            let original = CONFIG.read().unwrap().appearance.glass_style.clone();
            let material_root = backdrop
                .material_root
                .expect("liquid glass has a stable material host");
            for style in ["regular", "clear", "regular"] {
                CONFIG.write().unwrap().appearance.glass_style = style.into();
                detail::apply_glass_properties();
                let installed: i64 = msg_send![glass.0, style];
                assert_eq!(
                    installed,
                    expected(),
                    "live picker style must follow settings"
                );
                // The product rule (detail.rs: picker_panel_veil_hidden): clear glass drops the
                // panel-wide wash only when the readability tint is OFF; with the tint on, the
                // tinted veil IS the wash. The toggle predates this expectation's last update.
                let veil_expected_hidden = crate::theme::resolved_is_dark()
                    || (crate::config::effective_glass_style() == "clear"
                        && !crate::glass::glass_tint_enabled());
                for _ in 0..2 {
                    detail::apply_glass_properties();
                    assert_eq!(
                        detail::installed_picker_panel_veil_hidden(),
                        Some(veil_expected_hidden),
                        "the clear picker must not keep its panel-wide wash, while regular light keeps it"
                    );
                    assert_eq!(
                        crate::glass::owned_blur_layer_count(material_root.0),
                        1,
                        "a live glass restyle must reuse exactly one owned blur layer"
                    );
                }
            }
            CONFIG.write().unwrap().appearance.glass_style = original;
            detail::apply_glass_properties();
        }
        let expected = crate::glass::panel_outline_enabled()
            && backdrop.material != crate::glass::PanelMaterial::LiquidGlass
            && backdrop.material_root.is_some();
        match crate::glass::outline_state(&backdrop) {
            Some((width, colour_matches)) => {
                assert!(
                    expected,
                    "an outline was installed while the switch asked for none"
                );
                assert!(
                    (width - crate::theme::PANEL_OUTLINE_WIDTH).abs() < 1e-9,
                    "the outline's stroke width {width} is not the PANEL_OUTLINE_WIDTH token"
                );
                assert!(
                    colour_matches,
                    "the outline is not drawn in the material's outline token"
                );
            }
            None => assert!(
                !expected,
                "the switch asked for an outline, but none was installed (material={:?}, root={}, enabled={})",
                backdrop.material,
                backdrop.material_root.is_some(),
                crate::glass::panel_outline_enabled()
            ),
        }
        assert!(
            !crate::glass::outline_intercepts(&backdrop, crate::glass::outline_centre(&backdrop)),
            "the outline decoration must never be the hit-test result: it would swallow every click on the panel"
        );
        // The outline's colour must be the palette token, not whatever the layer happened to hold: the
        // theme's outline token (`glass_rim` on frost, `card_border` elsewhere) differs per mode and
        // material, so a stale value is a visibly wrong stroke. Only checked
        // when the outline is expected -- `--panel-outline=off` is a legitimate launch, and requiring a view
        // there would fail the very smoke that verifies the switch.
        if expected {
            let token =
                crate::glass::panel_outline_color(backdrop.material, &crate::theme::ui_palette());
            let expected = crate::ffi::hex_to_cg_color(token);
            let outline = crate::glass::outline_view_for_smoke(&backdrop)
                .expect("the outline view exists while the switch is on");
            let layer: *mut AnyObject = msg_send![outline, layer];
            assert!(
                !layer.is_null()
                    && crate::ffi::CGColorEqualToColor(
                        crate::ffi::layer_border_color(layer),
                        expected as *const c_void
                    ),
                "the outline must be drawn in the current theme's outline token"
            );
        }

        // The elevation shadow's silhouette has to enclose the *panel*: a path over the padded window would
        // put the shadow's darkest part in the padding, and a path never re-set after a resize would leave
        // the shadow the size of the previous panel. Both were wrong at least once while this was built, and
        // neither is visible in a token comparison, so both are asserted on the real geometry.
        //
        // Presence is asserted against the *effective* elevation rather than skipped when absent: a panel
        // that should have a shadow and has no path is exactly the silent-pass this check exists to stop.
        let shadow = crate::glass::carrier_shadow_path_rect(&backdrop);
        let expects_shadow = crate::glass::effective_panel_elevation_id() != "none";
        assert_eq!(
            shadow.is_some(),
            expects_shadow,
            "the picker's elevation is {} but its shadow path {} installed",
            crate::glass::effective_panel_elevation_id(),
            if shadow.is_some() { "is" } else { "is not" }
        );
        if let Some(shadow) = shadow {
            let window = (*PICKER_WINDOW.lock().unwrap())
                .expect("the picker window exists once the picker has been shown")
                .0;
            let panel = crate::glass::panel_frame_of(window);
            let insets = crate::glass::panel_insets_of(window);
            let padded = crate::theme::window_frame_for_panel(panel, insets);
            assert!(
                (shadow.w - panel.size.width).abs() < 1.0
                    && (shadow.h - panel.size.height).abs() < 1.0,
                "the shadow path must enclose the panel ({}x{}), not the padded window ({}x{})",
                panel.size.width,
                panel.size.height,
                padded.size.width,
                padded.size.height
            );
            // The panel sits inside the window by the padding, so the path must be offset by it: a path at
            // the window's origin would be the "expanded twice" mistake.
            assert!(
                (shadow.x - insets.left).abs() < 1.0 && (shadow.y - insets.bottom).abs() < 1.0,
                "the shadow path must sit at the panel's offset inside the window ({}, {}), not at {}",
                insets.left,
                insets.bottom,
                shadow.x
            );
        }
    }
    assert!(
        unsafe { detail::smoke_row_backdrop_paint_paths() },
        "selected+hovered row backdrops must match in the build and runtime repaint paths"
    );
    // All row actions use the same Tabler canvas and template-image loader.
    unsafe {
        for (symbol, what) in [
            ("layout-sidebar-left-expand", "detail pane"),
            ("map-pin-star", "pin"),
            ("trash-x", "delete"),
        ] {
            let image = super::text_style::detail_symbol_image(symbol);
            assert!(
                !image.is_null(),
                "the {what} row glyph ({symbol}) must resolve as a vector image"
            );
            let symbol_size: NSSize = msg_send![image, size];
            // Balanced by that helper's documented +1 retain for the button that shows it. The
            // send must be typed `-> v`: objc2's runtime check rejects `release` as returning an
            // object, which is what an untyped `let _: *mut AnyObject = msg_send![..]` asserts.
            release_obj(image);
            assert!(
                symbol_size.width == ACTION_GLYPH_SIZE && symbol_size.height == ACTION_GLYPH_SIZE,
                "the {what} row glyph ({symbol}) must have a drawn size; got {symbol_size:?}"
            );
        }
    }

    /// The clear-action label model must follow the current filter, query, setting, and locale.
    /// When the optional buttons are built, their titles and geometry must follow that model too.
    unsafe fn assert_clear_actions_match_scope() {
        let state = super::text_style::clear_action_applied().expect("the clear actions applied");
        let (clear, clear_all, widths, show_all) = (
            state.clear.clone(),
            state.clear_all.clone(),
            state.widths,
            state.show_all,
        );
        let expected = super::clip_clear_labels(
            *super::CLIP_FILTER.lock().unwrap(),
            super::with_clipboard_ui(|ui| !ui.search_query.is_empty()),
        );
        assert_eq!(
            (clear, clear_all),
            expected,
            "the clear actions must name the scope they clear"
        );
        let buttons = *CLEAR_HISTORY_ACTION_BUTTONS.lock().unwrap();
        if let Some(buttons) = buttons {
            let titles: Vec<String> = {
                buttons
                    .iter()
                    .map(|button| {
                        let title: *mut AnyObject = msg_send![button.0, title];
                        crate::ffi::nsstring_to_rust(title)
                    })
                    .collect()
            };
            assert_eq!(
                titles,
                vec![expected.0.clone(), expected.1.clone()],
                "the buttons must show the scope they clear"
            );
            let hidden: bool = msg_send![buttons[1].0, isHidden];
            assert_eq!(
                !hidden, show_all,
                "the clear-all button's visibility must follow the setting"
            );
            let frames: [NSRect; 2] = buttons.map(|button| msg_send![button.0, frame]);
            assert!(
                (frames[0].size.width - widths[0]).abs() < 0.5,
                "the plain clear must keep its text-hugging width"
            );
            if show_all {
                assert!(
                    frames[1].size.width >= widths[1],
                    "the visible clear-all button must fit its title"
                );
            }
            for button in buttons.iter() {
                let bounds: NSRect = msg_send![button.0, bounds];
                let areas: *mut AnyObject = msg_send![button.0, trackingAreas];
                let count: usize = msg_send![areas, count];
                let covered = (0..count).any(|i| {
                    let ta: *mut AnyObject = msg_send![areas, objectAtIndex: i];
                    let rect: NSRect = msg_send![ta, rect];
                    (rect.size.width - bounds.size.width).abs() < 0.5
                        && (rect.size.height - bounds.size.height).abs() < 0.5
                });
                assert!(
                    covered,
                    "a tracking area must cover the clear button's current bounds {bounds:?} (found {count})"
                );
            }
        }
    }

    /// The blank-area drag surface over the picker content, found by its class name. It is what makes
    /// every inert region of the panel draggable now that the three-dot handle is gone.
    /// The panel really opens on the pointer's display, in both `clipboard.picker_placement` modes.
    ///
    /// A1 because the screen and the placement are decided at summon time from live AppKit state: a
    /// pure test proves the derivation, this proves `show_picker` uses it, that the panel it puts on
    /// screen lands on the display the pointer is on, and that the two placements are actually
    /// different frames on that display (a mode that silently fell back would pass a screen check
    /// alone). On a one-display machine the screen half can only prove "the one display"; the
    /// placement half is asserted on any machine.
    ///
    /// It is also a restore test: the placement is written to `CONFIG` to drive each summon, and a
    /// failure anywhere in between must still put the developer's own value back.
    unsafe fn assert_picker_placement_on_the_cursor_display() {
        let original = CONFIG.read().unwrap().clipboard.picker_placement.clone();
        // A1 runs against the developer's real `config.toml`, so the write below is restored by a
        // guard rather than by the last line of the happy path: an assertion that fires midway
        // would otherwise leave the picker on another placement for every later launch. Only the
        // in-memory value is written here -- nothing schedules a persist, so the file is untouched.
        struct RestorePlacement(String);
        impl Drop for RestorePlacement {
            fn drop(&mut self) {
                CONFIG.write().unwrap().clipboard.picker_placement = self.0.clone();
            }
        }
        let _restore = RestorePlacement(original);
        let displays = super::picker::display_areas();
        // Which display the panel actually sits in, from the live panel rect.
        let placed_on = |panel: NSRect| {
            displays
                .iter()
                .map(|display| display.visible)
                .find(|visible| {
                    visible.origin.x <= panel.origin.x + 0.5
                        && panel.origin.x <= visible.origin.x + visible.size.width + 0.5
                        && visible.origin.y <= panel.origin.y + 0.5
                        && panel.origin.y <= visible.origin.y + visible.size.height + 0.5
                })
        };
        let primary = crate::overlay::hover::primary_screen_visible_frame()
            .expect("AppKit reports a primary display");
        // The summons below are real showings, so they close the one that is open -- and closing it
        // forgets the dragged anchor (`on_picker_hidden`), which the drag checks that run AFTER this
        // one rely on. Put the anchor back so this runner cannot leak session state into them.
        let anchor = super::drag::session_origin();
        struct RestoreAnchor(Option<NSPoint>);
        impl Drop for RestoreAnchor {
            fn drop(&mut self) {
                match self.0 {
                    Some(origin) => super::drag::set_session_origin(origin),
                    None => super::drag::on_picker_hidden(),
                }
            }
        }
        let _anchor = RestoreAnchor(anchor);
        // WHAT THIS RUNNER OWNS, once per mode: the panel is summoned fresh, it sits on the display
        // under the pointer, and it stays inside that display's visible area. That is the regression
        // it exists for. It does NOT own where on the display the panel lands: that needs the
        // summon's stored rect, and the runner cannot read it (the window and the panel report it
        // differently, measured ~56pt apart -- see the NOT RUN at the re-summon check below). An
        // equality against the derivation would therefore be measuring the harness, and a
        // difference-between-modes check is not a check at all: the two modes may legitimately
        // coincide.
        for placement in ["cursor", "center"] {
            CONFIG.write().unwrap().clipboard.picker_placement = placement.to_string();
            super::hide_picker();
            super::show_picker_for_development();
            let window = (*super::PICKER_WINDOW.lock().unwrap())
                .expect("the picker window exists once the picker has been shown")
                .0;
            let panel = crate::glass::panel_frame_of(window);
            let cursor: NSPoint = msg_send![class!(NSEvent), mouseLocation];
            let on_screen = super::picker::picker_host_screen(cursor, &displays, primary);
            assert_eq!(
                placed_on(panel),
                Some(on_screen),
                "{placement}: the summoned panel {panel:?} must sit on the display under the \
                 pointer {cursor:?} (expected {on_screen:?})"
            );
            // AppKit clamps the WINDOW, so the window is what has to fit: read its real frame
            // (the padded one, in AppKit's global coordinates, the same space `on_screen` is in)
            // and require all four edges inside that display's visible frame. A panel placed
            // inside the bare visible area but padded past it is exactly the defect this caught.
            let window_frame: NSRect = msg_send![window, frame];
            assert!(
                window_frame.origin.x >= on_screen.origin.x - 0.5
                    && window_frame.origin.x + window_frame.size.width
                        <= on_screen.origin.x + on_screen.size.width + 0.5
                    && window_frame.origin.y >= on_screen.origin.y - 0.5
                    && window_frame.origin.y + window_frame.size.height
                        <= on_screen.origin.y + on_screen.size.height + 0.5,
                "{placement}: the padded window {window_frame:?} must fit the visible area \
                 {on_screen:?}; AppKit moves it when it does not, and the panel then lands \
                 somewhere other than where it was placed"
            );
        }
    }

    unsafe fn drag_surface_in_content() -> *mut AnyObject {
        let parent = (*super::PICKER_CONTENT_PARENT.lock().unwrap())
            .expect("the picker content parent must be built")
            .0;
        let subviews: *mut AnyObject = msg_send![parent, subviews];
        let count: usize = msg_send![subviews, count];
        for index in 0..count {
            let view: *mut AnyObject = msg_send![subviews, objectAtIndex: index as isize];
            let class: *mut AnyObject = msg_send![view, class];
            let name = crate::ffi::nsstring_to_rust(msg_send![class, description]);
            if name == "OhMyTabClipboardDragSurface" {
                return view;
            }
        }
        std::ptr::null_mut()
    }

    /// The header controls' translated strings must follow a locale switch: the picker window is reused, so
    /// a label captured at build time keeps the language that was active when it was built (and VoiceOver
    /// keeps announcing it). Reads the live properties back, which is also what an assistive client sees.
    unsafe fn assert_header_strings_are_localized() {
        if let Some(button) = *super::PICKER_OPTIONS_ORB.lock().unwrap() {
            let label: *mut AnyObject = msg_send![button.0, accessibilityLabel];
            assert!(
                !label.is_null(),
                "the settings button must carry an accessibility label"
            );
            assert_eq!(
                crate::ffi::nsstring_to_rust(label),
                super::t("clipboard.open_settings"),
                "the settings button's accessibility label must follow the locale"
            );
            let tooltip: *mut AnyObject = msg_send![button.0, toolTip];
            assert!(
                !tooltip.is_null(),
                "the settings button must carry a tooltip"
            );
            assert_eq!(
                crate::ffi::nsstring_to_rust(tooltip),
                super::t("clipboard.open_settings"),
                "the settings button's tooltip must follow the locale"
            );
        }
    }

    /// The pin's STATE must be observable, not just its existence: the button is the panel's only
    /// stateful corner control, so the smoke proves that pinning and unpinning really change what it
    /// shows (glyph) and what it announces (accessibility label), and that a theme/locale refresh
    /// repaints it from the live value rather than leaving a stale state.
    unsafe fn assert_pin_button_reflects_state() {
        let Some(button) = *super::PICKER_PIN_BUTTON.lock().unwrap() else {
            panic!("the header must carry a pin button");
        };
        super::forget_pin();
        notifications::refresh_pin_button();
        let outline_label = crate::ffi::nsstring_to_rust(msg_send![button.0, accessibilityLabel]);
        assert_eq!(
            outline_label,
            super::t("clipboard.pin_off"),
            "an unpinned button must announce the unpinned state"
        );
        super::pin(400.0);
        notifications::refresh_pin_button();
        let filled_label = crate::ffi::nsstring_to_rust(msg_send![button.0, accessibilityLabel]);
        assert_eq!(
            filled_label,
            super::t("clipboard.pin_on"),
            "a pinned button must announce the pinned state, not only an action name"
        );
        assert_ne!(
            outline_label, filled_label,
            "the two states must be distinguishable to assistive clients"
        );
        // A locale/theme refresh must repaint the live state, not reset it.
        crate::ui_coordinator::apply_theme_and_locale_refresh();
        assert!(super::is_pinned(), "a refresh must not clear the pin");
        let after_refresh = crate::ffi::nsstring_to_rust(msg_send![button.0, accessibilityLabel]);
        assert_eq!(
            after_refresh,
            super::t("clipboard.pin_on"),
            "a refresh must repaint the pinned state"
        );
        // Unpinning must be a pure state flip: the panel is meant to STAY on screen until the next
        // outside click, so the properties that pinning changed must not be restored here (doing so
        // can move a cross-Space panel or make it vanish). The regression this pins down is the
        // "apply the properties in the unpin branch" defect.
        let window = (*super::PICKER_WINDOW.lock().unwrap())
            .expect("the picker window must exist")
            .0;
        // Apply the pinned properties, then drive the REAL button action to unpin: calling unpin()
        // directly would bypass whatever the action itself does, which is exactly where the
        // "restore in the unpin branch" defect lived. The still-visible panel must keep the pinned
        // properties, because restoring them at unpin can move a cross-Space panel or make it vanish.
        notifications::apply_pin_window_properties();
        let pinned_hides: bool = msg_send![window, hidesOnDeactivate];
        assert!(!pinned_hides, "a pinned panel must not hide on deactivate");
        // Fire the action IMP directly: the action signature is -(void)togglePanelPin:(id)sender,
        // and performSelector: would pass a Sel where an object belongs (that threw
        // NSInvalidArgumentException). methodForSelector gives the IMP; calling it with the button as
        // the sender is exactly what a click does.
        // methodForSelector returns an unsafe function pointer ('^v'), not an object ('^?'); cast
        // through the raw runtime instead of objc2's checked msg_send!.
        extern "C" {
            fn class_getInstanceMethod(cls: *mut c_void, sel: Sel) -> *mut c_void;
            fn method_getImplementation(method: *mut c_void) -> *mut c_void;
            fn object_getClass(obj: *mut c_void) -> *mut c_void;
        }
        // The action lives on the TARGET class (the clipboard observer), not on the button class, so
        // look the IMP up there and call it with the button as the sender - exactly what a click
        // through the target/action machinery does.
        let target: *mut AnyObject = msg_send![button.0, target];
        assert!(!target.is_null(), "the pin button must have a target");
        let method = class_getInstanceMethod(
            object_getClass(target as *mut c_void),
            sel!(togglePanelPin:),
        );
        assert!(
            !method.is_null(),
            "the target class must implement togglePanelPin:"
        );
        let imp = method_getImplementation(method);
        assert!(!imp.is_null(), "the method must have an implementation");
        let call: unsafe extern "C" fn(*mut c_void, Sel, *mut c_void) = std::mem::transmute(imp);
        call(
            target as *mut c_void,
            sel!(togglePanelPin:),
            button.0 as *mut c_void,
        );
        assert!(!super::is_pinned(), "the button action must unpin");
        let after_unpin: bool = msg_send![window, hidesOnDeactivate];
        assert!(
            !after_unpin,
            "unpinning must not restore the window properties while the panel is still visible"
        );

        // This is the smoke's first detail open: verify the initial viewport before any reuse
        // can repair stale autoresizing geometry, as well as retained picker window properties.
        super::rebuild_rows();
        show_detail_for_sel();
        assert!(
            super::detail_visible(),
            "the detail must open for this check"
        );
        assert_detail_uses_picker_panel();
        let detail_hides: bool = msg_send![window, hidesOnDeactivate];
        assert_eq!(
            detail_hides, after_unpin,
            "opening detail after unpin must retain the picker's window properties"
        );
        // Close the detail again; the smoke continues from a quiet panel.
        hide_detail();

        // Only the actual hide restores the properties.
        notifications::apply_pin_window_properties_for_hidden_panel();
        let hides: bool = msg_send![window, hidesOnDeactivate];
        assert!(hides, "hiding the panel restores hidesOnDeactivate");
        super::forget_pin();
        notifications::refresh_pin_button();
    }

    /// A pinned paste must not be sent blindly: the hand-back arms, and cancellations (a newer paste,
    /// the panel hiding) must clear it so a stale request can never paste later. Asserted on state,
    /// because the actual keystroke delivery is A2 territory.
    unsafe fn assert_paste_handback_state_is_bounded() {
        assert!(
            !super::handback_in_flight(),
            "no paste hand-back may be armed outside a pinned paste"
        );
        // Cancelling an unarmed hand-back is a no-op and must not panic or leak.
        super::paste_handback::cancel();
        assert!(!super::handback_in_flight());
        // The target PID is fixed when the request starts and the Cmd+V event is posted directly
        // to that process. The pure target gate allows our own PID while the pinned panel is active,
        // but rejects a different frontmost app; the unit tests cover both decisions. What is
        // assertable here is that cancellation leaves no stale request armed.
        assert!(
            !super::handback_in_flight(),
            "cancel must clear the request"
        );

        // A row click must not leave an edited search field as first responder while a
        // process-targeted Cmd+V is being delivered.
        let window = (*super::PICKER_WINDOW.lock().unwrap())
            .expect("the picker window must exist")
            .0;
        let search = (*super::SEARCH_FIELD.lock().unwrap())
            .expect("the search field must exist")
            .0;
        let _: bool = msg_send![window, makeFirstResponder: search];
        assert!(
            super::paste_handback::restore_picker_responder(),
            "the pinned paste hand-back must restore the list responder after row selection"
        );
    }

    /// A press anywhere outside the search field must end its editing session. The picker's other
    /// surfaces never take first responder on a press (rows are buttons, blank regions start a
    /// drag, the header/footer controls are buttons), so AppKit left the field editor in place: the
    /// caret and the focused ring stayed, and the next keystroke kept filtering instead of driving
    /// the list. A press on the field itself must NOT end it -- caret placement and the drawn clear
    /// × belong to the field.
    unsafe fn assert_press_outside_search_field_ends_editing() {
        let window = (*super::PICKER_WINDOW.lock().unwrap())
            .expect("the picker window must exist")
            .0;
        let container = (*super::PICKER_CONTAINER.lock().unwrap())
            .expect("the picker container must exist")
            .0;
        let search = (*super::SEARCH_FIELD.lock().unwrap())
            .expect("the search field must exist")
            .0;
        // Begin an editing session exactly as a press on the field does.
        let started: bool = msg_send![window, makeFirstResponder: search];
        assert!(started, "the search field must accept first responder");
        let editor: *mut AnyObject = msg_send![search, currentEditor];
        assert!(
            !editor.is_null(),
            "the search field must be editing for this check"
        );
        let bounds: NSRect = msg_send![search, bounds];
        let bar: NSRect =
            msg_send![search, convertRect: bounds, toView: std::ptr::null::<AnyObject>()];
        // A press on the bar keeps editing (the click belongs to the field).
        let inside = NSPoint::new(bar.origin.x + 4.0, bar.origin.y + bar.size.height / 2.0);
        assert!(
            !super::end_search_editing_for_press(inside),
            "a press on the search field itself must not end its editing"
        );
        let still_editing: *mut AnyObject = msg_send![search, currentEditor];
        assert!(
            !still_editing.is_null(),
            "a press on the search field must keep it editing"
        );
        // A press outside it (just below the bar) ends editing and returns the keyboard to the list.
        let outside = NSPoint::new(bar.origin.x + bar.size.width / 2.0, bar.origin.y - 1.0);
        assert!(
            super::end_search_editing_for_press(outside),
            "a press outside the search field must end its editing"
        );
        let editor_after: *mut AnyObject = msg_send![search, currentEditor];
        assert!(
            editor_after.is_null(),
            "the search field must not be editing after an outside press"
        );
        let responder: *mut AnyObject = msg_send![window, firstResponder];
        assert_eq!(
            responder, container,
            "the list must take the keyboard back after a press outside the search field"
        );

        // The same press delivered through the window's sendEvent: override: the wiring, not just
        // the helper. A right-button press is used because the blank regions and the controls
        // ignore it (a left press down there would start a panel drag or fire a control action),
        // while the window hook treats every mouse-button press alike.
        let reopened: bool = msg_send![window, makeFirstResponder: search];
        assert!(
            reopened,
            "the search field must accept first responder again"
        );
        let number: isize = msg_send![window, windowNumber];
        let event: *mut AnyObject = msg_send![
            class!(NSEvent),
            mouseEventWithType: 3u64,
            location: outside,
            modifierFlags: 0u64,
            timestamp: 0.0f64,
            windowNumber: number,
            context: std::ptr::null::<AnyObject>(),
            eventNumber: 0isize,
            clickCount: 1isize,
            pressure: 1.0f32
        ];
        super::clipboard_window_send_event(window as *mut c_void, sel!(sendEvent:), event);
        let wired_editor: *mut AnyObject = msg_send![search, currentEditor];
        assert!(
            wired_editor.is_null(),
            "a press delivered to the window must end the search field's editing"
        );
        let wired_responder: *mut AnyObject = msg_send![window, firstResponder];
        assert_eq!(
            wired_responder, container,
            "the window's press path must return the keyboard to the list"
        );
    }

    /// Option+V must recover when AppKit has hidden the panel but the intent flag stayed true.
    /// This constructs that exact stale state and invokes the same callback the event bridge uses.
    unsafe fn assert_shortcut_reopens_appkit_hidden_panel() {
        let originally_enabled = CONFIG.read().unwrap().clipboard.enabled;
        CONFIG.write().unwrap().clipboard.enabled = true;
        super::forget_pin();
        show_picker();
        assert_pinned_picker_glass_tracks_key_state();
        let window = (*super::PICKER_WINDOW.lock().unwrap())
            .expect("the picker window must exist")
            .0;
        let _: () = msg_send![window, orderOut: std::ptr::null::<AnyObject>()];
        // Simulate an AppKit hide that did not reach our resign-key handler: the window is gone,
        // while this flag still contains the last showing's intent.
        super::PICKER_VISIBLE.store(true, Ordering::SeqCst);
        assert!(
            !super::picker_is_visible(),
            "the setup must leave the actual panel hidden"
        );
        super::on_clipboard_toggle(
            std::ptr::null_mut(),
            sel!(onClipboardToggled:),
            std::ptr::null_mut(),
        );
        assert!(
            super::picker_is_visible(),
            "Option+V must reopen a hidden panel even when the intent flag is stale"
        );
        let hides_on_deactivate: bool = msg_send![window, hidesOnDeactivate];
        assert!(
            !hides_on_deactivate,
            "a visible unpinned panel must stay under the explicit dismiss handlers instead of AppKit hiding it silently"
        );
        hide_picker();
        CONFIG.write().unwrap().clipboard.enabled = originally_enabled;
    }

    /// Liquid Glass's passive appearance is compensated only while a pinned picker has resigned
    /// key; returning key restores the configured tint unchanged.
    unsafe fn assert_pinned_picker_glass_tracks_key_state() {
        let original_material = CONFIG.read().unwrap().appearance.panel_material.clone();
        CONFIG.write().unwrap().appearance.panel_material = "liquid-glass".into();
        crate::clipboard::apply_backdrop_material();
        let glass_supported = objc2::runtime::AnyClass::get(c"NSGlassEffectView").is_some();
        let effective_material = crate::glass::PanelMaterial::effective();
        let skipped_reason = if !glass_supported {
            Some("NSGlassEffectView is unavailable on this macOS version")
        } else if crate::theme::reduce_transparency_enabled() {
            Some("Reduce Transparency correctly selected the opaque fallback")
        } else if crate::dev_flags::value("panel-material").is_some()
            && effective_material != crate::glass::PanelMaterial::LiquidGlass
        {
            Some("the launch material override selected a non-glass surface")
        } else {
            None
        };
        if let Some(reason) = skipped_reason {
            crate::log_info!("[smoke-clipboard] passive Liquid Glass check skipped: {reason}");
            CONFIG.write().unwrap().appearance.panel_material = original_material;
            crate::clipboard::apply_backdrop_material();
            return;
        }
        assert_eq!(
            effective_material,
            crate::glass::PanelMaterial::LiquidGlass,
            "Glass is available and enabled, so the smoke must exercise its installed compensation layer"
        );
        let layer = (*super::PICKER_BACKDROP.lock().unwrap())
            .and_then(|backdrop| backdrop.compensation_layer)
            .expect("Liquid Glass must install its passive compensation layer");
        let window = (*super::PICKER_WINDOW.lock().unwrap())
            .expect("the picker window must exist")
            .0;
        assert!(super::pin(500.0), "the smoke must exercise a pinned panel");
        notifications::apply_pin_window_properties();

        let center: *mut AnyObject = msg_send![class!(NSNotificationCenter), defaultCenter];
        let resigned: *mut AnyObject = make_nsstring("NSWindowDidResignKeyNotification");
        let _: () = msg_send![center, postNotificationName: resigned, object: window];
        CFRelease(resigned as *const c_void);
        let visible_after_resign: bool = msg_send![window, isVisible];
        assert!(
            visible_after_resign,
            "a pinned picker must remain visible after resigning key"
        );
        let inactive_color = crate::ffi::layer_background_color(layer.0);
        assert!(!inactive_color.is_null());
        assert_eq!(
            crate::ffi::CGColorGetAlpha(inactive_color as *const c_void),
            crate::glass::INACTIVE_GLASS_COMPENSATION_ALPHA as f64 / 255.0,
            "a pinned picker that resigns key must apply the established passive-glass compensation"
        );

        let became_key: *mut AnyObject = make_nsstring("NSWindowDidBecomeKeyNotification");
        let _: () = msg_send![center, postNotificationName: became_key, object: window];
        CFRelease(became_key as *const c_void);
        let visible_after_become_key: bool = msg_send![window, isVisible];
        assert!(visible_after_become_key);
        let active_color = crate::ffi::layer_background_color(layer.0);
        assert!(!active_color.is_null());
        assert_eq!(
            crate::ffi::CGColorGetAlpha(active_color as *const c_void),
            0.0,
            "regaining key must remove passive-glass compensation"
        );
        super::forget_pin();
        notifications::apply_pin_window_properties();
        CONFIG.write().unwrap().appearance.panel_material = original_material;
        crate::clipboard::apply_backdrop_material();
    }

    /// The drag surface and the header controls must exist in the LIVE view tree, not merely as
    /// geometry in a pure function: the blank-area surface the A2 drag scenario presses, and a
    /// settings button wired to the action that opens the settings page. The surface is found by
    /// class and then exercised through its own `hitTest:`, so a surface that exists but accepts
    /// (or declines) the wrong regions fails here.
    unsafe fn assert_header_controls_are_live() {
        let header = (*super::PICKER_HEADER_STRIP.lock().unwrap())
            .expect("the picker header strip must be built")
            .0;
        let (search, pause, options, pin, close) = super::picker_header_frames();
        let band = super::picker_drag_band_frame();

        let subviews: *mut AnyObject = msg_send![header, subviews];
        let count: usize = msg_send![subviews, count];
        // Every header orb, keyed by its action, so the family's shared surface can be asserted.
        // Found through the whole subtree: a frosted or liquid-glass material wraps each control in
        // its own shell, so the buttons are grandchildren of the strip, not its direct subviews.
        let mut orbs: Vec<(&str, *mut AnyObject)> = Vec::new();
        for (name, action) in [
            ("options", sel!(toggleFilterPopover:)),
            ("pin", sel!(togglePanelPin:)),
            ("pause", sel!(togglePauseRecording:)),
        ] {
            let button = find_button_answering(header, action);
            if !button.is_null() {
                orbs.push((name, button));
            }
        }
        let found_settings = find_button_answering(header, sel!(toggleFilterPopover:));
        let found_close = !find_button_answering(header, sel!(pickerClose:)).is_null();
        // The recording control is one of the corner orbs, not a bare glyph: it must carry the same
        // 1pt orb border they do. A missing border is exactly the defect this family check exists
        // for -- the pause orb shipped without one and read as a different kind of control. The
        // detail toggle is no longer a header orb: it belongs to each row, left of that row's pin.
        assert_eq!(
            orbs.len(),
            3,
            "the header must carry the three orbs (options, pin, pause); got {:?}",
            orbs.iter().map(|(name, _)| *name).collect::<Vec<_>>()
        );
        let mut detail_orbs = 0usize;
        for index in 0..count {
            let view: *mut AnyObject = msg_send![subviews, objectAtIndex: index as isize];
            let is_button: bool = msg_send![view, isKindOfClass: class!(NSButton)];
            if !is_button {
                continue;
            }
            let action: Sel = msg_send![view, action];
            if action == sel!(toggleDetailPanel:) {
                detail_orbs += 1;
            }
        }
        assert_eq!(
            detail_orbs, 0,
            "the header strip must no longer carry a detail toggle; each row owns one"
        );
        let mut border_widths: Vec<(&str, f64)> = Vec::new();
        for (name, button) in &orbs {
            let layer: *mut AnyObject = msg_send![*button, layer];
            assert!(!layer.is_null(), "the {name} orb must own a layer");
            let width: f64 = msg_send![layer, borderWidth];
            border_widths.push((name, width));
        }
        for (name, width) in &border_widths {
            assert!(
                (*width - 1.0).abs() < 0.01,
                "the {name} orb must draw the shared 1pt orb border; measured {width} (all: {:?})",
                border_widths
            );
        }
        // A state change is applied while the pointer still sits on the orb (the click that caused
        // it never left the button). The refresh must therefore keep the hover wash: refreshing with
        // a hard-coded "not hovered" drops the fill and the hover ink until the pointer leaves and
        // comes back, which is the defect this assertion exists for.
        let pause_button = orbs
            .iter()
            .find(|(name, _)| *name == "pause")
            .map(|(_, button)| *button)
            .expect("the pause orb must be present");
        let background = || -> *mut std::ffi::c_void {
            let layer: *mut AnyObject = msg_send![pause_button, layer];
            crate::ffi::layer_background_color(layer)
        };
        super::set_pause_orb_hovered(false);
        super::refresh_pause_button();
        let idle = background();
        super::set_pause_orb_hovered(true);
        super::refresh_pause_button();
        let hovered = background();
        assert!(
            !idle.is_null() && !hovered.is_null(),
            "the pause orb must keep a background colour in both states"
        );
        assert!(
            !crate::ffi::CFEqual(idle as *const _, hovered as *const _),
            "refreshing the pause orb while the pointer stays over it must keep the hover wash"
        );
        super::set_pause_orb_hovered(false);
        super::refresh_pause_button();
        // Hiding does not reliably deliver mouseExited to the buttons (see hide_picker), so the hide
        // path must clear the recorded hover itself. Without that, the next summon paints the hover
        // wash until the pointer happens to leave and re-enter the orb.
        let live_background = |name: &str| -> *mut std::ffi::c_void {
            let button = (*super::PICKER_PAUSE_BUTTON.lock().unwrap())
                .map(|pointer| pointer.0)
                .unwrap_or(std::ptr::null_mut());
            assert!(!button.is_null(), "the {name} orb must stay live");
            let layer: *mut AnyObject = msg_send![button, layer];
            crate::ffi::layer_background_color(layer)
        };
        let idle_before_hide = live_background("pause");
        super::set_pause_orb_hovered(true);
        super::refresh_pause_button();
        super::hide_picker();
        assert!(
            !super::pause_orb_hovered(),
            "hiding the picker must clear the pause orb's recorded hover state"
        );
        assert!(
            crate::ffi::CFEqual(
                live_background("pause") as *const _,
                idle_before_hide as *const _
            ),
            "hiding the picker must restore the pause orb's non-hover style"
        );
        super::show_picker();
        super::refresh_pause_button();
        assert!(found_close, "the header must still carry the close button");
        assert!(
            !found_settings.is_null(),
            "the header's options orb must exist and target toggleFilterPopover:"
        );
        // The blank-area drag surface must be the topmost content subview and cover the whole
        // content, accept the blank top band and decline the search field. A surface that exists but
        // is buried (or one that hit-tests everything) leaves the panel undraggable or swallows the
        // controls, and neither shows up in the pure geometry.
        let surface = drag_surface_in_content();
        assert!(
            !surface.is_null(),
            "the panel must carry the blank-area drag surface"
        );
        let parent = (*super::PICKER_CONTENT_PARENT.lock().unwrap())
            .expect("the picker content parent must be built")
            .0;
        let parent_subviews: *mut AnyObject = msg_send![parent, subviews];
        let parent_count: usize = msg_send![parent_subviews, count];
        let topmost: *mut AnyObject =
            msg_send![parent_subviews, objectAtIndex: parent_count as isize - 1];
        assert_eq!(
            topmost, surface,
            "the drag surface must be the topmost content subview"
        );
        let content_bounds: NSRect = msg_send![parent, bounds];
        let surface_frame: NSRect = msg_send![surface, frame];
        assert_eq!(
            surface_frame, content_bounds,
            "the drag surface must cover the whole content"
        );
        // The band and the search field live in the flipped header strip; the hit test takes a point
        // in the content parent's (non-flipped) coordinates.
        let header_frame: NSRect = msg_send![header, frame];
        let to_parent = |local: NSPoint| -> NSPoint {
            NSPoint::new(
                header_frame.origin.x + local.x,
                header_frame.origin.y + header_frame.size.height - local.y,
            )
        };
        let band_point = to_parent(NSPoint::new(
            band.origin.x + band.size.width / 2.0,
            band.origin.y + band.size.height / 2.0,
        ));
        let hit_blank: *mut AnyObject = msg_send![surface, hitTest: band_point];
        assert_eq!(
            hit_blank, surface,
            "the blank top band must resolve to the drag surface"
        );
        let search_point = to_parent(NSPoint::new(
            search.origin.x + search.size.width / 2.0,
            search.origin.y + search.size.height / 2.0,
        ));
        let hit_search: *mut AnyObject = msg_send![surface, hitTest: search_point];
        assert!(
            hit_search.is_null(),
            "the search field must keep its own click; the drag surface must decline it"
        );
        // The fix that makes the capsule clickable lives in the drag target classification. The
        // `hitTest:` above still passes with that classification reverted, because the point it feeds
        // resolves to something the older code already handled -- so it never covered the case where
        // AppKit reports the glass SHELL for a press over the control inside it. Assert the
        // classification directly on the real ancestor chain instead. Only glass shells are
        // asserted: the plain container between the shell and the field is background by design, and
        // the shell walk is what reaches through it, so requiring it to own the click would be wrong.
        {
            let search_view = (*super::SEARCH_FIELD.lock().unwrap())
                .expect("the search field must be built")
                .0;
            let mut ancestor: *mut AnyObject = search_view;
            let mut shells = 0usize;
            while !ancestor.is_null() && ancestor != header {
                if super::drag::the_shell_defers_for_test(ancestor) {
                    assert!(
                        super::drag::the_target_owns_the_click_for_test(ancestor),
                        "a glass shell above the search field must own the click, or a press there starts a panel drag"
                    );
                    shells += 1;
                }
                ancestor = msg_send![ancestor, superview];
            }
            // Under the opaque material there is no shell at all: the field hangs directly off the
            // strip, which the hitTest above already covers. The shells assertion applies only when
            // the material actually wrapped the control.
            let wrapped =
                crate::glass::PanelMaterial::effective() != crate::glass::PanelMaterial::Opaque;
            assert!(
                shells > 0 || !wrapped,
                "a non-opaque material must wrap the search field in a shell, or this check covers nothing"
            );
        }

        // The pin is the corner row's third glyph. It is found by ACTION, so a rename that left the
        // header without a working pin fails here, and its frame is checked against the geometry
        // that no-overlap proof is written against.
        // Searched through the subtree: glass materials wrap the control in their own shell.
        let pin_view = find_button_answering(header, sel!(togglePanelPin:));
        let found_pin = !pin_view.is_null();
        if found_pin {
            let frame = frame_in_header(pin_view, header);
            assert_eq!(
                frame, pin,
                "the pin button must sit in the frame the geometry reserves for it"
            );
            let label: *mut AnyObject = msg_send![pin_view, accessibilityLabel];
            assert!(
                !label.is_null(),
                "the pin must state its state to assistive clients, not just show a glyph"
            );
        }
        assert!(
            found_pin,
            "the header must carry a pin button targeting togglePanelPin:"
        );
        // The recording control is found by ACTION too: a rename that left the panel without a
        // working pause entry fails here, and its frame is checked against the geometry above.
        let pause_view = find_button_answering(header, sel!(togglePauseRecording:));
        let found_pause = !pause_view.is_null();
        if found_pause {
            let frame = frame_in_header(pause_view, header);
            assert_eq!(
                frame, pause,
                "the pause orb must sit in the frame the geometry reserves for it"
            );
            let label: *mut AnyObject = msg_send![pause_view, accessibilityLabel];
            assert!(
                !label.is_null(),
                "the pause orb must state whether it pauses or resumes recording"
            );
        }
        assert!(
            found_pause,
            "the header must carry a pause-recording orb targeting togglePauseRecording:"
        );
        let options_frame = frame_in_header(found_settings, header);
        assert_eq!(
            options_frame, options,
            "the options orb must sit in the frame the geometry reserves for it"
        );
        // The controls share the search row and may not overlap: the search field gives up
        // their width, and the frames are the ones the geometry names.
        assert!(search.origin.x + search.size.width <= pause.origin.x);
        assert!(pause.origin.x + pause.size.width <= options.origin.x);
        assert!(options.origin.x + options.size.width <= pin.origin.x);
        assert!(pin.origin.x + pin.size.width <= close.origin.x);
        let options_hidden: bool = msg_send![found_settings, isHidden];
        assert!(!options_hidden, "the options orb must be visible");
        // The rect `--e2e-state` publishes for this orb is what an A2 scenario clicks. It used to be
        // read straight off the button, which under a glass material reports the position INSIDE the
        // shell -- `(0, 0, 34, 34)` for a control drawn near the right edge -- so the scenario clicked
        // the panel's top-left corner and reported that the options popover never opened. Assert the
        // published rect against the geometry, not against the view it happens to be read from: a
        // fix that only re-arranged the read would keep the wrong number.
        let published = super::picker_settings_rect_top_left()
            .expect("the settings orb rect must be published while the header is built");
        assert_eq!(
            published,
            (options.origin.x, options.origin.y, options.size.width, options.size.height),
            "the published settings-orb rect must be where the orb is drawn, not its shell-local frame"
        );
        // The orb is a circle drawn with masksToBounds, and the "filter active" dot rides in its
        // corner. The clip is what the dot has to clear, so both are asserted on the live layer
        // tree: a corner radius without the mask leaves the dot painting over the square corner,
        // and a dot frame drifting into the ring is what the report was about.
        let orb_layer: *mut AnyObject = msg_send![found_settings, layer];
        let clips: bool = msg_send![orb_layer, masksToBounds];
        assert!(
            clips,
            "the options orb must clip its sublayers to its circle"
        );
        let corner_radius: f64 = msg_send![orb_layer, cornerRadius];
        assert_eq!(
            corner_radius,
            super::PICKER_ORB_SIZE / 2.0,
            "the orb's clip must be the circle its frame draws"
        );
        let dot = (*super::OPTIONS_ORB_DOT.lock().unwrap())
            .expect("the options orb must carry its filter dot")
            .0;
        let dot_frame: NSRect = msg_send![dot, frame];
        assert_eq!(
            dot_frame,
            super::options_orb_dot_frame(),
            "the dot must sit in the frame the geometry reserves for it"
        );
        assert!(
            super::orb_dot_is_drawn_in_full(super::PICKER_ORB_SIZE, dot_frame),
            "the option orb's dot must be drawn whole inside the orb (frame {dot_frame:?})"
        );
    }

    /// Every button in `view`'s subtree that answers `action`, depth-first, in view order.
    ///
    /// The header orbs are NOT always direct subviews: `install_glass_chrome` wraps each control in
    /// an `NSGlassEffectView` or `NSVisualEffectView` for the frosted and liquid-glass materials and
    /// adds only that shell to the strip. A lookup that reads one level therefore finds zero orbs on
    /// every material except opaque, which is why this walks the whole subtree.
    unsafe fn buttons_answering(view: *mut AnyObject, action: Sel, out: &mut Vec<*mut AnyObject>) {
        if view.is_null() {
            return;
        }
        let is_button: bool = msg_send![view, isKindOfClass: class!(NSButton)];
        if is_button {
            let own: Sel = msg_send![view, action];
            if own == action {
                out.push(view);
            }
        }
        let children: *mut AnyObject = msg_send![view, subviews];
        if children.is_null() {
            return;
        }
        let count: usize = msg_send![children, count];
        for index in 0..count {
            let child: *mut AnyObject = msg_send![children, objectAtIndex: index as isize];
            buttons_answering(child, action, out);
        }
    }

    /// The first button in `view`'s subtree answering `action`, or null.
    unsafe fn find_button_answering(view: *mut AnyObject, action: Sel) -> *mut AnyObject {
        let mut found = Vec::new();
        buttons_answering(view, action, &mut found);
        found.first().copied().unwrap_or(std::ptr::null_mut())
    }

    /// The frame a header control OCCUPIES, in the header strip's coordinate space.
    ///
    /// A glass-wrapped control is not positioned by its own frame: `install_glass_chrome` builds a
    /// shell at the reserved frame, hands the control to `setContentView:`, and never recentres it,
    /// so the control's own frame is in the shell's space and describes the shell's content box
    /// rather than where the control appears. When the control sits inside such a shell, the shell
    /// is the view whose frame answers "where is this control on screen".
    unsafe fn frame_in_header(view: *mut AnyObject, header: *mut AnyObject) -> NSRect {
        // Walk up until the ancestor that the header actually positions. The liquid-glass branch
        // nests the control inside NSGlassEffectView > ContentHolderView, so one level is not enough
        // and an intermediate holder answers with its own local frame.
        let mut current = view;
        for _ in 0..8 {
            let parent: *mut AnyObject = msg_send![current, superview];
            if parent.is_null() || parent == header {
                break;
            }
            current = parent;
        }
        let f: NSRect = msg_send![current, frame];
        f
    }

    // Footer shortcut legends must survive the fonts they are drawn with, in every shipped
    // locale: a label whose frame was sized for a smaller font than the one it renders with
    // wraps out of its one-line-high field and silently loses its tail.
    unsafe {
        assert!(
            footer_legends_layout_is_sane(),
            "clipboard footer legends must render fully"
        );
        let original_locale = CONFIG.read().unwrap().i18n.locale.clone();
        // A query is active so the scope wording (the widest variant) is what must survive.
        super::with_clipboard_ui(|ui| ui.search_query = "apple".to_string());
        update_clear_action_labels();
        for locale in ["en", "zh-Hans", "zh-Hant"] {
            crate::i18n::apply_config_locale(locale);
            refresh_localized_ui();
            assert!(
                footer_legends_layout_is_sane(),
                "clipboard footer legends must render fully in locale={locale}"
            );
            assert_header_strings_are_localized();
            // A locale refresh re-measures the reservation and re-applies the current scope; it
            // used to reset both to the two short labels.
            assert_clear_actions_match_scope();
        }
        super::with_clipboard_ui(|ui| ui.search_query.clear());
        crate::i18n::apply_config_locale(&original_locale);
        refresh_localized_ui();
    }
    // Delete/undo GUI smoke: delete the top image through the real list-focus path, then use
    // Cmd+Z to restore it; its cache must survive the undo window without duplication.
    unsafe {
        let c_opt = *PICKER_CONTAINER.lock().unwrap();
        if let Some(c) = c_opt {
            set_picker_selection(0);
            rebuild_rows();
            let original = {
                let hist = CLIP_HISTORY.lock().unwrap();
                hist.iter().find(|entry| entry.image.is_some()).cloned()
            }
            .expect("clipboard smoke must contain an image entry");
            let hash = original.image.as_ref().unwrap().hash;
            let ev_delete = make_key_event(51);
            container_key_down(c.0 as *mut c_void, sel!(keyDown:), ev_delete as *mut c_void);
            assert!(
                !CLIP_HISTORY
                    .lock()
                    .unwrap()
                    .iter()
                    .any(|entry| same_clip_entry_identity(entry, &original)),
                "backspace must remove the selected clipboard entry"
            );
            let ev_undo = make_key_event_with_modifiers(6, 0x0010_0000);
            container_key_down(c.0 as *mut c_void, sel!(keyDown:), ev_undo as *mut c_void);
            let hist = CLIP_HISTORY.lock().unwrap();
            assert_eq!(
                hist.iter()
                    .filter(|entry| same_clip_entry_identity(entry, &original))
                    .count(),
                1,
                "Cmd+Z must restore exactly one entry"
            );
            assert!(
                cache_read_image(hash).is_some(),
                "undo must retain image bytes"
            );
        }
    }
    // Delete keeps the detail open: with the detail expanded, Backspace removes the selected
    // row and the panel follows the selection onto the entry that took its slot -- it must not
    // collapse (the mock's `detailOpen && !currentItem()` rule). Restored with Cmd+Z so the
    // fixtures survive for the later steps.
    unsafe {
        let c_opt = *PICKER_CONTAINER.lock().unwrap();
        if let Some(c) = c_opt {
            // Display index 1 is a text entry (0 is the image fixture, which has no
            // detail text view): selecting it keeps every content assertion below a
            // real check instead of a skipped `if let`.
            set_picker_selection(1);
            rebuild_rows();
            super::picker::show_detail_for_sel();
            assert!(
                super::detail_visible(),
                "the detail must open before the delete under test"
            );
            // The selection stays on the slot, so the entry at display index 2 before the
            // delete is what the retargeted detail must show afterwards. The fixtures put
            // text entries at both indices; a missing or empty target must fail, not skip.
            let (deleted_marker, next_marker) = {
                let hist = CLIP_HISTORY.lock().unwrap();
                let marker = |i: usize| {
                    with_clipboard_ui(|ui| ui.filtered.get(i).copied())
                        .and_then(|h| hist.get(h))
                        .map(|e| e.text.chars().take(24).collect::<String>())
                };
                (
                    marker(1).expect("fixture entry 1 must carry text"),
                    marker(2).expect("fixture entry 2 must carry text"),
                )
            };
            let probe_of = |marker: &str| {
                let probe = marker
                    .split_whitespace()
                    .max_by_key(|w| w.len())
                    .unwrap_or(marker)
                    .to_owned();
                assert!(!probe.is_empty(), "the detail probe must not be empty");
                probe
            };
            let deleted_probe = probe_of(&deleted_marker);
            let next_probe = probe_of(&next_marker);
            // The detail renders code with visible-space formatting, so a fragment of the
            // raw entry text, not the whole rendered string, is the check.
            let assert_detail_text = |expected: &str| {
                let text_view = (*DETAIL_TEXT_VIEW.lock().unwrap())
                    .map(|v| v.0)
                    .expect("a text entry's detail must own a text view");
                let string: *mut AnyObject = msg_send![text_view, string];
                let rendered = nsstring_to_rust(string);
                assert!(
                    rendered.contains(expected),
                    "the detail must show the selected entry (missing {expected:?})"
                );
            };
            let ev_delete = make_key_event(51);
            container_key_down(c.0 as *mut c_void, sel!(keyDown:), ev_delete as *mut c_void);
            assert!(
                super::detail_visible(),
                "backspace must keep the detail open on the next entry"
            );
            assert_detail_text(&next_probe);
            // Cmd+Z restores the deleted entry and re-selects it: the open detail must
            // follow the selection back to the restored entry, not stay on the retarget.
            let ev_undo = make_key_event_with_modifiers(6, 0x0010_0000);
            container_key_down(c.0 as *mut c_void, sel!(keyDown:), ev_undo as *mut c_void);
            assert!(
                super::detail_visible(),
                "undo must keep the detail open on the restored entry"
            );
            assert_detail_text(&deleted_probe);
            super::hide_detail();
        }
    }
    // Clear-entry GUI smoke: the plain clear is always visible; the opt-in "clear all" appears
    // beside it only with the setting on, and both remain hit-testable in either state. Clear
    // scopes are covered by pure logic tests so this smoke retains all fixtures for the
    // subsequent detail path.
    unsafe {
        // The clear actions live in the options popover now (step C): the label state is
        // still computed, and the orb the popover anchors to must exist.
        update_clear_action_labels();
        assert!(clear_action_applied().is_some());
        assert!(
            (*PICKER_OPTIONS_ORB.lock().unwrap()).is_some(),
            "the options orb must exist for the popover to anchor to"
        );
        let buttons = *CLEAR_HISTORY_ACTION_BUTTONS.lock().unwrap();
        if let Some(buttons) = buttons {
            // Hit-test from the window's content view, with the point converted to window
            // coordinates. (The panel's elevation-outline work nested the content parent inside a
            // padded container, so hit-testing `parent` directly with parent-local coordinates
            // silently tested a point shifted by that container's origin.)
            let content: *mut AnyObject = {
                let win: *mut AnyObject = msg_send![buttons[0].0, window];
                msg_send![win, contentView]
            };
            let is_hit_testable = |button: *mut AnyObject| -> bool {
                let bounds: NSRect = msg_send![button, bounds];
                let in_window: NSRect = msg_send![button, convertRect: bounds, toView: std::ptr::null_mut::<objc2::runtime::AnyObject>()];
                let center = NSPoint::new(
                    in_window.origin.x + in_window.size.width / 2.0,
                    in_window.origin.y + in_window.size.height / 2.0,
                );
                let hit: *mut AnyObject = msg_send![content, hitTest: center];
                hit == button
            };
            let original_separate = CONFIG.read().unwrap().clipboard.separate_clear_all;
            // Setting off (the default): only the plain clear is visible and hit-testable; the
            // clear-all button is hidden with a zero-size frame so it can never catch a click.
            CONFIG.write().unwrap().clipboard.separate_clear_all = false;
            update_clear_action_labels();
            let frame0: NSRect = msg_send![buttons[0].0, frame];
            let hidden1: bool = msg_send![buttons[1].0, isHidden];
            assert!(
                hidden1,
                "clear-all button must hide while the setting is off"
            );
            assert!(
                frame0.size.width > 0.0,
                "the plain clear must keep a real frame while the setting is off"
            );
            assert!(
                is_hit_testable(buttons[0].0),
                "the plain clear must remain directly hit-testable (frame0={frame0:?})"
            );
            // Setting on: both buttons visible side by side (plain clear left, clear-all right) with
            // the shared gap, and both hit-testable.
            CONFIG.write().unwrap().clipboard.separate_clear_all = true;
            update_clear_action_labels();
            let frames: [NSRect; 2] = buttons.map(|button| msg_send![button.0, frame]);
            assert!(frames[0].origin.x < frames[1].origin.x);
            assert_eq!(frames[0].origin.y, frames[1].origin.y);
            assert_eq!(
                frames[1].origin.x - (frames[0].origin.x + frames[0].size.width),
                super::CLEAR_ACTION_GAP
            );
            for button in buttons {
                assert!(
                    is_hit_testable(button.0),
                    "clear action button must remain directly hit-testable"
                );
            }
            CONFIG.write().unwrap().clipboard.separate_clear_all = original_separate;
            update_clear_action_labels();
            let orb = (*PICKER_OPTIONS_ORB.lock().unwrap()).expect("the options orb must exist");
            let hidden: bool = msg_send![orb.0, isHidden];
            assert!(!hidden, "the options orb must remain visible");
        }
    }
    // Options-popover smoke: open it through the real entry point and check the view the user gets.
    // - Every row's label colour goes through the shared hex helper; an unknown selector here
    //   (`+[NSColor colorWithHex:]`) aborted the whole build at first paint, and only building the
    //   real popover can show that.
    // - Building must NOT clear the open flag: the state drives outside-click dismissal, keyboard
    //   navigation and `--e2e-state`, and a rebuild used to close the popover it was building.
    // - The popover is flipped and laid out downwards from POPOVER_TOP inside a bottom-up parent,
    //   so its top edge really sits under the orbs and its rows run in filter order.
    unsafe {
        dismiss_filter_popover();
        assert!(!super::filter_popover_open());
        super::toggle_filter_popover();
        assert!(
            super::filter_popover_open(),
            "building the options popover must leave it open"
        );
        let popover = (*FILTER_POPOVER.lock().unwrap())
            .expect("opening the options popover must build its view")
            .0;
        let parent = (*super::PICKER_CONTENT_PARENT.lock().unwrap())
            .expect("the picker content parent must be built")
            .0;
        let superview: *mut AnyObject = msg_send![popover, superview];
        assert_eq!(superview, parent, "the popover must be a content subview");
        let popover_flipped: objc2::runtime::Bool = msg_send![popover, isFlipped];
        assert!(
            popover_flipped.as_bool(),
            "the popover must be flipped so its rows stack top-down"
        );
        let parent_bounds: NSRect = msg_send![parent, bounds];
        let parent_flipped: objc2::runtime::Bool = msg_send![parent, isFlipped];
        let frame: NSRect = msg_send![popover, frame];
        let popover_top = super::detail::top_offset_of(
            frame.origin.y,
            parent_bounds.size.height,
            frame.size.height,
            parent_flipped.as_bool(),
        );
        assert_eq!(
            popover_top,
            super::detail::filter_popover_top(parent_bounds.size.height, frame.size.height),
            "the popover's top edge must sit at its anchor offset below the panel's top"
        );
        assert!(
            popover_top + frame.size.height <= parent_bounds.size.height + 0.001,
            "the whole popover menu must fit inside the panel (top={popover_top}, h={}, panel_h={})",
            frame.size.height,
            parent_bounds.size.height
        );
        // Row order: index 0 (the first filter) is the topmost, and the tags are the filter order.
        let rows = popover_filter_rows(popover);
        assert_eq!(
            rows.len(),
            super::CLIP_FILTER_ROWS.len(),
            "every filter row must exist"
        );
        for pair in rows.windows(2) {
            assert!(
                pair[0].1 < pair[1].1,
                "filter rows must stack downwards in index order (got {rows:?})"
            );
            assert_eq!(
                pair[1].0,
                pair[0].0 + 1,
                "row tags must follow the filter order"
            );
        }
        // The settings action must not advertise a chord. The panel does not listen for one --
        // ⌘, only works from the menu bar -- and printing it promised a shortcut that does
        // nothing on this surface (measured: the row showed "⌘ ," while the key did nothing).
        let settings_label = super::t("clipboard.open_settings");
        let mut settings_rows = 0;
        let subviews: *mut AnyObject = msg_send![popover, subviews];
        let subview_count: usize = msg_send![subviews, count];
        for index in 0..subview_count {
            let view: *mut AnyObject = msg_send![subviews, objectAtIndex: index as isize];
            let responds: bool = msg_send![view, respondsToSelector: sel!(action)];
            if !responds {
                continue;
            }
            let action: Sel = msg_send![view, action];
            if action != sel!(openClipboardSettings:) {
                continue;
            }
            settings_rows += 1;
            let accessible: *mut AnyObject = msg_send![view, accessibilityLabel];
            let tooltip: *mut AnyObject = msg_send![view, toolTip];
            assert!(!accessible.is_null() && !tooltip.is_null());
            assert_eq!(
                crate::ffi::nsstring_to_rust(accessible),
                settings_label,
                "the settings row must announce only its label, with no chord appended"
            );
            assert_eq!(crate::ffi::nsstring_to_rust(tooltip), settings_label);
            // The chord lived in the trailing column; with no hint the row paints no trailing text.
            let children: *mut AnyObject = msg_send![view, subviews];
            let decoration: *mut AnyObject = msg_send![children, lastObject];
            assert!(!decoration.is_null());
            let columns: *mut AnyObject = msg_send![decoration, subviews];
            let column_count: usize = msg_send![columns, count];
            assert_eq!(
                column_count, 2,
                "the settings row must draw symbol + label only, never a trailing hint column"
            );
        }
        assert_eq!(
            settings_rows, 1,
            "the options popover needs its settings row"
        );
        dismiss_filter_popover();
        assert!(
            !super::filter_popover_open(),
            "dismissing must clear the open flag"
        );
        assert!(
            FILTER_POPOVER.lock().unwrap().is_none(),
            "dismissing must remove the view"
        );
    }
    // Build the real menu under each configured material, including a live transition while open.
    unsafe {
        let original_material = CONFIG.read().unwrap().appearance.panel_material.clone();
        for material in ["liquid-glass", "frost", "opaque"] {
            CONFIG.write().unwrap().appearance.panel_material = material.into();
            super::detail::apply_backdrop_material();
            super::toggle_filter_popover();
            let popover = (*FILTER_POPOVER.lock().unwrap())
                .expect("menu must be built")
                .0;
            let window: *mut AnyObject = msg_send![popover, window];
            assert!(
                !window.is_null(),
                "menu must enter its window before finalizing its clip"
            );
            assert_eq!(popover_filter_rows(popover).len(), CLIP_FILTER_ROWS.len());
            super::detail::apply_glass_properties();
            let rebuilt = (*FILTER_POPOVER.lock().unwrap())
                .expect("live updates keep the menu open")
                .0;
            assert_eq!(popover_filter_rows(rebuilt).len(), CLIP_FILTER_ROWS.len());
            dismiss_filter_popover();
        }
        CONFIG.write().unwrap().appearance.panel_material = original_material;
        super::detail::apply_backdrop_material();
    }
    // The date headings no longer carry a destructive clear button: history clearing is grouped
    // into the options menu, matching the design.
    unsafe {
        if let Some(container) = picker_container_ptr() {
            rebuild_rows();
            for round in 0..2 {
                rebuild_rows();
                assert_eq!(
                    date_heading_clear_button_count(container),
                    0,
                    "rebuild {round} left a date-heading clear button outside the options menu"
                );
            }
        }
    }
    // Clear-action scope smoke: a typed query renames the plain clear to the "current" wording
    // (and the opt-in clear-all to "all results"); clearing the query through the shared path
    // (the × key, the field's Esc, a fresh summon) restores the category wording. Clearing the
    // query by hand in the list-focus Esc branch used to leave a stale scope on the buttons.
    unsafe {
        assert_header_controls_are_live();
        assert_pin_button_reflects_state();
        assert_paste_handback_state_is_bounded();
        assert_press_outside_search_field_ends_editing();
        assert_shortcut_reopens_appkit_hidden_panel();
        // A theme switch must repaint the picker in place without disturbing the drag surface or the
        // pin: the surface is the topmost content subview, and a refresh that rebuilt content on top of
        // it (or that read as a pin change) would silently disable the drag.
        {
            let original_theme = CONFIG.read().unwrap().appearance.theme.clone();
            for theme in ["light", "dark"] {
                CONFIG.write().unwrap().appearance.theme = theme.to_string();
                crate::ui_coordinator::apply_theme_and_locale_refresh();
                let surface = drag_surface_in_content();
                assert!(
                    !surface.is_null(),
                    "the drag surface must survive a {theme} theme refresh"
                );
                let parent = (*super::PICKER_CONTENT_PARENT.lock().unwrap())
                    .expect("the picker content parent must be built")
                    .0;
                let subviews: *mut AnyObject = msg_send![parent, subviews];
                let count: usize = msg_send![subviews, count];
                let topmost: *mut AnyObject =
                    msg_send![subviews, objectAtIndex: count as isize - 1];
                assert_eq!(
                    topmost, surface,
                    "a {theme} theme refresh must leave the drag surface topmost"
                );
            }
            CONFIG.write().unwrap().appearance.theme = original_theme;
            crate::ui_coordinator::apply_theme_and_locale_refresh();
            // A theme/locale/material refresh repaints the picker in place; it must NOT read as (or
            // cause) a pin change. A pinned panel that silently lost its pin on a light/dark switch
            // would change behaviour because of a visual setting (design review, round 2).
            super::pin(500.0);
            crate::ui_coordinator::apply_theme_and_locale_refresh();
            assert!(
                super::is_pinned() && super::frozen_height() == Some(500.0),
                "a theme/locale refresh must preserve the pin and its frozen height"
            );
            super::forget_pin();
        }
        // The moved position lasts exactly one showing and never reaches the configuration file (the
        // A2 drag scenario asserts the across-a-relaunch half of the same promise).
        super::drag::set_session_origin(NSPoint::new(42.0, 42.0));
        super::drag::on_picker_hidden();
        assert!(
            super::drag::session_origin().is_none(),
            "hiding the picker must forget the dragged position"
        );
        super::with_clipboard_ui(|ui| ui.search_query = "apple".to_string());
        update_clear_action_labels();
        assert_eq!(
            super::text_style::clear_action_applied().unwrap().clear,
            super::t("clipboard.clear_button_query"),
            "a typed query must name the current view"
        );
        clear_search();
        assert_clear_actions_match_scope();
    }
    // Search smoke: set a query -> rebuild (filtered display) -> arrow navigation within the
    // filtered list -> clear restores everything.
    unsafe {
        super::with_clipboard_ui(|ui| ui.search_query = "apple".to_string());
        rebuild_rows();
        let c_opt = *PICKER_CONTAINER.lock().unwrap();
        if let Some(c) = c_opt {
            let ev = make_key_event(125); // ↓ / down arrow
            container_key_down(c.0 as *mut c_void, sel!(keyDown:), ev as *mut c_void);
        }
        // Search-field down-arrow: the delegate command interception (moveDown:) moves focus
        // into the list and selects the first filtered entry. The handler is called directly
        // -- in the real chain the field editor translates ↓ to moveDown: and invokes it.
        if let Some(_f) = *SEARCH_FIELD.lock().unwrap() {
            search_field_do_command(
                std::ptr::null_mut(),
                sel!(control:textView:doCommandBySelector:),
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                sel!(moveDown:),
            );
        }
        // Up at the list top: focus jumps back to the search field (query kept); the
        // search field's begin-editing delegate callback (search_field_began_editing) clears
        // the selection -> the highlight disappears.
        let c_opt = *PICKER_CONTAINER.lock().unwrap();
        if let Some(c) = c_opt {
            let ev = make_key_event(126); // ↑ / up arrow
            container_key_down(c.0 as *mut c_void, sel!(keyDown:), ev as *mut c_void);
        }
        // Assert: after focus enters the search field the selection is cleared (no row
        // highlight).
        assert_eq!(
            super::picker_selection(),
            NO_SELECTION,
            "selection must clear when focus moves into the search field"
        );
        // Esc level one: clear the query and restore the full list (list-focus path).
        let ev_esc = make_key_event(53);
        let c_opt = *PICKER_CONTAINER.lock().unwrap();
        if let Some(c) = c_opt {
            container_key_down(c.0 as *mut c_void, sel!(keyDown:), ev_esc as *mut c_void);
        }
        clear_search();
    }
    // The placement checks summon the panel twice, which closes whatever showing is open and
    // forgets its dragged anchor. The drag checks later on open from a fresh showing at the
    // configured position, so one is put up here and left there.
    unsafe {
        assert_picker_placement_on_the_cursor_display();
        super::hide_picker();
        super::show_picker();
        super::picker::reset_picker_to_configured_position();
    }
    // Keyboard-navigation smoke: build a real NSEvent and drive container_key_down, covering
    // arrow -> select -> scroll-into-view (once panicked on a wrong return-type encoding for
    // scrollRectToVisible:).
    unsafe {
        // Take the pointer first, then enter the block: the if-let scrutinee's temporary
        // MutexGuard lives until the block ends, and container_key_down -> rebuild_rows
        // re-locks PICKER_CONTAINER inside the block -- a self-deadlock on the same thread
        // (the smoke run used to hang; sample confirmed the stack stuck in rebuild_rows' lock).
        let c_opt = *PICKER_CONTAINER.lock().unwrap();
        if let Some(c) = c_opt {
            let ev = make_key_event(125); // ↓ / down arrow
            container_key_down(c.0 as *mut c_void, sel!(keyDown:), ev as *mut c_void);
            let ev2 = make_key_event(126); // ↑ / up arrow
            container_key_down(c.0 as *mut c_void, sel!(keyDown:), ev2 as *mut c_void);
            // Scroll several times: each scroll fires the clip-view bounds-change notification
            // -> the indicator-update path (setOpacity: once panicked on a float/double
            // encoding mismatch; the smoke run must cover it).
            for step in 1..=5u8 {
                let _: () = msg_send![c.0, scrollPoint: NSPoint::new(0.0, step as f64 * 30.0)];
            }
        }
    }
    // Blank-area drag end to end: move the panel through the real gesture path, then check every claim
    // the feature makes -- the window follows, the detail round trip keeps the dragged position, the
    // double-click reset returns to the configured one, and a hidden-then-reshown picker is back at the
    // configured position (the "one showing" promise, through the REAL hide path rather than the
    // cleanup helper the assertions above call directly). Without this, a `hide_picker()` that forgot
    // the cleanup would pass every other check in this file.
    unsafe {
        let panel_rect = || -> (f64, f64, f64, f64) {
            super::picker_frame_top_left().expect("the picker must have a frame while it is shown")
        };
        let baseline = panel_rect();
        // Grab the reported drag band, so the gesture goes through the same containment check a real
        // press does: the band is reported in the panel's points, top-left based.
        let grip = super::picker_grip_rect_top_left().expect("the picker must have a drag band");
        let screen_height = crate::overlay::hover::primary_screen_frame()
            .expect("a primary screen")
            .size
            .height;
        // Screen coordinates (AppKit, bottom-left origin) for the press point and the target: the panel's
        // top-left is top-left based, so y flips through the primary screen's height.
        let to_appkit = |x: f64, y: f64| NSPoint::new(x, screen_height - y);
        let from = to_appkit(
            baseline.0 + grip.0 + grip.2 / 2.0,
            baseline.1 + grip.1 + grip.3 / 2.0,
        );
        // The release clamps the panel inside the screen's visible frame so it stays reachable.
        // The picker opens relative to the pointer, so a fixed +90/+60 can land past an edge on one
        // cursor position and not on another: pick the direction with room to spare, so the drag
        // measures "the panel follows the pointer" instead of the release clamp.
        let visible = super::drag::e2e_picker_visible_frame()
            .expect("the picker must have a visible frame to drag inside");
        let panel_bottom_appkit = screen_height - (baseline.1 + baseline.3);
        let right_room = visible.origin.x + visible.size.width - (baseline.0 + baseline.2);
        let left_room = baseline.0 - visible.origin.x;
        let up_room = visible.origin.y + visible.size.height - (panel_bottom_appkit + baseline.3);
        let down_room = panel_bottom_appkit - visible.origin.y;
        let dx = if right_room >= 90.0 {
            90.0
        } else if left_room >= 90.0 {
            -90.0
        } else {
            0.0
        };
        let dy = if down_room >= 60.0 {
            60.0
        } else if up_room >= 60.0 {
            -60.0
        } else {
            0.0
        };
        assert!(
            dx != 0.0 && dy != 0.0,
            "the picker has no room to drag ({right_room}/{left_room}pt horizontally, {up_room}/{down_room}pt vertically)"
        );
        let to = NSPoint::new(from.x + dx, from.y - dy);

        // A blank press near the panel's LEFT edge must drag the panel too: the gesture is not tied to
        // the reported band, to a centered mark, or to the middle of the panel. 20pt from the PANEL's
        // left edge, deliberately NOT derived from the band, so the point cannot move with the geometry
        // it is meant to test. Reset afterwards so the rest of this block measures from the configured
        // position.
        let near_left = to_appkit(baseline.0 + 20.0, baseline.1 + grip.1 + grip.3 / 2.0);
        super::drag::e2e_drag(
            near_left,
            NSPoint::new(near_left.x + 25.0, near_left.y - 15.0),
        );
        let dragged_from_the_edge = panel_rect();
        assert!(
            (dragged_from_the_edge.0 - (baseline.0 + 25.0)).abs() < 1.5
                && (dragged_from_the_edge.1 - (baseline.1 + 15.0)).abs() < 1.5,
            "a press inside the top bar but far from the dots must drag the panel (moved to {},{}, expected {},{})",
            dragged_from_the_edge.0,
            dragged_from_the_edge.1,
            baseline.0 + 25.0,
            baseline.1 + 15.0
        );
        super::picker::reset_picker_to_configured_position();
        let restored = panel_rect();
        assert!(
            (restored.0 - baseline.0).abs() < 1.5 && (restored.1 - baseline.1).abs() < 1.5,
            "the reset after the edge drag must return the panel to the configured position"
        );

        // A blank click, and a wobble under the threshold: neither may move the panel, and neither
        // may leave the closed hand pushed (the press does that regardless of travel).
        let before_click = panel_rect();
        super::drag::e2e_drag(from, from);
        assert!(
            !super::drag::e2e_cursor_is_closed(),
            "a blank click must not leave the closed hand cursor held"
        );
        assert_eq!(
            panel_rect(),
            before_click,
            "a blank click must not move the panel"
        );
        super::drag::e2e_drag(from, NSPoint::new(from.x + 1.0, from.y - 1.0));
        assert!(
            !super::drag::e2e_cursor_is_closed(),
            "a wobble under the drag threshold must not leave the closed hand cursor held"
        );
        assert_eq!(
            panel_rect(),
            before_click,
            "a wobble under the drag threshold must not move the panel"
        );

        super::drag::e2e_drag(from, to);
        let dragged = panel_rect();
        assert!(
            (dragged.0 - (baseline.0 + dx)).abs() < 1.5
                && (dragged.1 - (baseline.1 + dy)).abs() < 1.5,
            "the panel must follow the drag: dragged to ({},{}), expected ({},{})",
            dragged.0,
            dragged.1,
            baseline.0 + dx,
            baseline.1 + dy
        );
        // The anchor is what a detail panel's close restores, so it has to be where the drag ENDED. It is a
        // point in AppKit screen coordinates (bottom-left origin, the panel's bottom edge), while the
        // reported rect is top-left based, so the comparison converts the dragged rect's top edge back.
        let anchor = super::drag::session_origin().expect("a finished drag must leave an anchor");
        let dragged_appkit_origin_y = screen_height - dragged.1 - dragged.3;
        assert!(
            (anchor.x - dragged.0).abs() < 1.5 && (anchor.y - dragged_appkit_origin_y).abs() < 1.5,
            "the anchor must be the dragged position ({} ,{}), not the press-time one (panel top-left {},{})",
            anchor.x,
            anchor.y,
            dragged.0,
            dragged.1
        );

        // Detail round trip: opening it must not move the panel horizontally (the defect was that the
        // group layout re-derived x and snapped a dragged panel back), and the position a close restores
        // must be the dragged anchor rather than where the gesture started.
        //
        // Close whatever earlier steps left open first, then open TWICE: the first open goes through the
        // open animation, whose model frame has not landed without a run-loop turn, while the second takes
        // the "already visible" path and applies the frames immediately. That second path is also the one a
        // selection change while the detail is open takes -- exactly the case that re-derived the x.
        super::hide_detail();
        assert!(
            !super::detail_visible(),
            "the detail must be closed before the round trip under test"
        );
        super::set_picker_selection(0);
        rebuild_rows();
        super::picker::show_detail_for_sel();
        assert!(
            super::detail_visible(),
            "the detail panel must open for the selected entry"
        );
        // Check before the repeated open can repair stale initial autoresizing geometry.
        assert_detail_uses_picker_panel();
        // The origin a close restores: this is the wiring that returns the panel to where the drag ended.
        let restore_origin = (*super::DETAIL_PICKER_ORIGINAL_ORIGIN.lock().unwrap())
            .expect("opening the detail must capture the origin its close restores");
        assert!(
            (restore_origin.x - anchor.x).abs() < 1.5 && (restore_origin.y - anchor.y).abs() < 1.5,
            "the origin a detail close restores must be the dragged anchor ({},{}), found ({},{})",
            anchor.x,
            anchor.y,
            restore_origin.x,
            restore_origin.y
        );
        super::picker::show_detail_for_sel();
        let opened = panel_rect();
        assert_detail_uses_picker_panel();
        // Widening keeps the panel's centre (the mock's `.is-expanded` grows symmetrically):
        // the expanded panel's x shifts left by half the added width, clamped at the screen
        // edge when the centred frame would overflow. The panel width is measured from the
        // live rect, not the layout helper.
        let panel_w = opened.2;
        let screen = crate::overlay::hover::primary_screen_frame().expect("a primary screen");
        let centred_x = dragged.0 + (dragged.2 - panel_w) / 2.0;
        let min_x = screen.origin.x + super::PICKER_EDGE_MARGIN;
        let max_x = screen.origin.x + screen.size.width - super::PICKER_EDGE_MARGIN;
        let expected_x = if panel_w >= screen.size.width {
            min_x
        } else {
            centred_x.max(min_x).min(max_x - panel_w)
        };
        assert!(
            (opened.0 - expected_x).abs() < 1.5,
            "an expanded panel must keep the centre (expected x {}, found {})",
            expected_x,
            opened.0
        );
        if expected_x == centred_x {
            assert!(
                ((opened.0 + panel_w / 2.0) - (dragged.0 + dragged.2 / 2.0)).abs() < 1.5,
                "an expanded panel that fits must keep its centre x ({}, found {})",
                dragged.0 + dragged.2 / 2.0,
                opened.0 + panel_w / 2.0
            );
        }
        super::hide_detail();
        assert!(
            !super::detail_visible(),
            "the detail must close again for the reset below"
        );

        // Double-click reset: back to the configured position, which is where this showing started.
        super::picker::reset_picker_to_configured_position();
        let reset = panel_rect();
        assert!(
            (reset.0 - baseline.0).abs() < 1.5 && (reset.1 - baseline.1).abs() < 1.5,
            "the reset must return the panel to the configured position ({},{}), found ({},{})",
            baseline.0,
            baseline.1,
            reset.0,
            reset.1
        );

        // The lifecycle: drag, hide through the real path, summon again -- the configured position decides
        // again, and nothing of the drag survives.
        super::drag::e2e_drag(from, to);
        assert!(super::drag::session_origin().is_some());
        super::hide_picker();
        assert!(
            super::drag::session_origin().is_none(),
            "hiding the picker must forget the dragged position through the real hide path"
        );
        super::show_picker();
        let reshown = panel_rect();
        // A re-summon lands back at the configured position. This could not be decided while the
        // summon and the reset disagreed in y (~56pt): that was AppKit clamping the shadow-padded
        // window, which `configured_picker_frame` now accounts for, so the two agree and the check
        // is asserted again rather than reported as NOT RUN.
        assert!(
            (reshown.0 - baseline.0).abs() < 1.5 && (reshown.1 - baseline.1).abs() < 1.5,
            "a re-summoned picker must be back at the configured position ({},{}), found ({},{})",
            baseline.0,
            baseline.1,
            reshown.0,
            reshown.1
        );

        // A detail closed a moment ago, then a blank grab before its queued orderOut runs: the queued
        // call belongs to a detail the app already considers closed, so it must still complete. Cancelling it
        // (what the first version of the drag did) left the window ordered front, transparent and collapsed
        // with nothing left to retry. This runs last because the run-loop turn below can also deliver the
        // picker's own resign-key handling.
        super::picker::show_detail_for_sel();
        super::hide_detail();
        let detail_window = super::DETAIL_WINDOW.lock().unwrap().map(|w| w.0);
        super::drag::e2e_drag(from, to);
        let run_loop: *mut AnyObject = msg_send![class!(NSRunLoop), currentRunLoop];
        let limit: *mut AnyObject = msg_send![class!(NSDate), dateWithTimeIntervalSinceNow: 0.6f64];
        let _: () = msg_send![run_loop, runUntilDate: limit];
        if let Some(window) = detail_window {
            let visible: bool = msg_send![window, isVisible];
            assert!(
                !visible,
                "the detail window must be ordered out after its close, even when a blank region is grabbed before the queued call runs"
            );
        }
    }
    // Detail/pin smoke: → opens the detail (text), ↓ follows it (stays open), ← pins while
    // keeping the detail open, and → closes it; an image entry's → opens its detail (lazy
    // .detail generation); with the detail open, Esc's level one closes the detail only.
    unsafe {
        super::set_picker_selection(0);
        rebuild_rows();
        let c_opt = *PICKER_CONTAINER.lock().unwrap();
        if let Some(c) = c_opt {
            // Right: expand the detail for display 0 (the newest recorded entry, an image ->
            // the image branch).
            let ev = make_key_event(124);
            container_key_down(c.0 as *mut c_void, sel!(keyDown:), ev as *mut c_void);
            assert!(
                super::detail_visible(),
                "right arrow must open the detail panel"
            );
            assert_detail_uses_picker_panel();
            // Down: the detail follows the selection (stays open); the selection moves to a
            // text entry -> the full-text branch.
            let ev = make_key_event(125);
            container_key_down(c.0 as *mut c_void, sel!(keyDown:), ev as *mut c_void);
            assert!(
                super::detail_visible(),
                "the detail must stay open while navigating"
            );
            assert_detail_uses_picker_panel();
            let row = ROW_HOVER_VIEWS
                .lock()
                .unwrap()
                .iter()
                .find_map(|row| {
                    let tag: isize = msg_send![row.content.0, tag];
                    (tag >= 0 && tag as usize == super::picker_selection()).then_some(row.content.0)
                })
                .expect("the selected long-code row must be materialized");
            let attributed: *mut AnyObject = msg_send![row, attributedTitle];
            let key = make_nsstring("NSParagraphStyle");
            let paragraph: *mut AnyObject = msg_send![attributed, attribute: key, atIndex: 0usize, effectiveRange: std::ptr::null_mut::<NSRange>()];
            CFRelease(key as *const c_void);
            assert!(
                !paragraph.is_null(),
                "long row must carry its paragraph style"
            );
            let line_break: isize = msg_send![paragraph, lineBreakMode];
            assert_eq!(line_break, 4, "long single-line row must truncate its tail");
            // An overflowing text detail must use stable full layout plus the native scroller
            // and open at AppKit's actual top. Simulate bounds crossing both endpoints; the
            // notification callback only refreshes the capsules and must never rewrite the
            // clip view (rubber banding is native elasticity's job).
            let wrapped_scroll = DETAIL_SCROLL_VIEW
                .lock()
                .unwrap()
                .expect("text detail must install a scroll view")
                .0;
            // The scroll document also holds the code gutter and metadata; text APIs belong
            // to its NSTextView child, not the enclosing NSView.
            let wrapped_text = (*DETAIL_TEXT_VIEW.lock().unwrap())
                .expect("wrapped detail must install a text view")
                .0;
            let wrapped_string: *mut AnyObject = msg_send![wrapped_text, string];
            let wrapped_horizontal: bool = msg_send![wrapped_scroll, hasHorizontalScroller];
            assert!(
                !wrapped_horizontal,
                "soft-wrap detail must remove the horizontal scroller"
            );
            assert!(
                nsstring_to_rust(wrapped_string).contains('\u{2028}'),
                "long code detail must contain custom soft-wrap separators"
            );
            assert!(
                DETAIL_SOURCE_MAP.lock().unwrap().is_some(),
                "custom soft wraps must retain a source map for copying"
            );

            let detail_content = DETAIL_CONTENT.lock().unwrap().unwrap().0;
            let wrap_button = detail_wrap_button(detail_content);
            assert!(
                !wrap_button.is_null(),
                "code detail must install a wrap button"
            );
            // The save-as button is only presence-checked: clicking it would present the
            // NSSavePanel modal loop, which tests must not trigger.
            let save_as_button = detail_save_as_button(detail_content);
            assert!(
                !save_as_button.is_null(),
                "detail toolbar must install a save-as button"
            );
            // Both actions are children of the SCROLLING DOCUMENT now, so their frames are in the
            // document's coordinates: one placed past its width is clipped away, which happened
            // while the x still came from the panel width.
            for (name, button) in [
                ("the wrap switch", wrap_button),
                ("save-as", save_as_button),
            ] {
                let container: *mut AnyObject = msg_send![button, superview];
                let container_frame: NSRect = msg_send![container, frame];
                let button_frame: NSRect = msg_send![button, frame];
                assert!(
                    button_frame.origin.x >= 0.0
                        && button_frame.origin.x + button_frame.size.width
                            <= container_frame.size.width,
                    "{name} ({}..{}) must fit inside the document (width {})",
                    button_frame.origin.x,
                    button_frame.origin.x + button_frame.size.width,
                    container_frame.size.width
                );
            }
            // Hit-testing, not just performClick: the switch was once covered by the chip added
            // above it, so a click never reached it while `performClick:` still worked. Only this
            // shape catches that regression.
            {
                let container: *mut AnyObject = msg_send![wrap_button, superview];
                let hit: *mut AnyObject =
                    msg_send![container, hitTest: detail_hit_in_switch(wrap_button)];
                assert_eq!(
                    hit, wrap_button,
                    "a click inside the wrap switch must reach the switch, not the chip over it"
                );
            }
            let _: () = msg_send![wrap_button, performClick: std::ptr::null::<AnyObject>()];
            let no_wrap_scroll = DETAIL_SCROLL_VIEW
                .lock()
                .unwrap()
                .expect("no-wrap detail must rebuild its scroll view")
                .0;
            let no_wrap_doc: *mut AnyObject = msg_send![no_wrap_scroll, documentView];
            let no_wrap_text = (*DETAIL_TEXT_VIEW.lock().unwrap())
                .expect("no-wrap detail must install a text view")
                .0;
            let no_wrap_string: *mut AnyObject = msg_send![no_wrap_text, string];
            let no_wrap_horizontal: bool = msg_send![no_wrap_scroll, hasHorizontalScroller];
            let no_wrap_frame: NSRect = msg_send![no_wrap_doc, frame];
            let no_wrap_clip: *mut AnyObject = msg_send![no_wrap_scroll, contentView];
            let no_wrap_bounds: NSRect = msg_send![no_wrap_clip, bounds];
            assert!(
                !no_wrap_horizontal,
                "no-wrap mode must use only the custom horizontal indicator"
            );
            assert!(
                DETAIL_HORIZONTAL_SCROLL_INDICATOR.lock().unwrap().is_some(),
                "no-wrap mode must install a custom horizontal indicator"
            );
            assert!(
                !nsstring_to_rust(no_wrap_string).contains('\u{2028}'),
                "no-wrap mode must display the untouched source"
            );
            // No-wrap mode carries the source map too (midpoints depend on it for lossless copy), and the
            // displayed text must contain midpoint markers and no U+2028 other than real spaces.
            assert!(DETAIL_SOURCE_MAP.lock().unwrap().is_some());
            assert!(
                no_wrap_frame.size.width > no_wrap_bounds.size.width,
                "long source lines must overflow the horizontal viewport"
            );

            for indicator in [
                *DETAIL_SCROLL_INDICATOR.lock().unwrap(),
                *DETAIL_HORIZONTAL_SCROLL_INDICATOR.lock().unwrap(),
            ]
            .into_iter()
            .flatten()
            {
                let bounds: NSRect = msg_send![indicator.0, bounds];
                let center = NSPoint::new(bounds.size.width / 2.0, bounds.size.height / 2.0);
                let parent: *mut AnyObject = msg_send![detail_content, superview];
                let point: NSPoint = msg_send![indicator.0, convertPoint: center, toView: parent];
                let root: *mut AnyObject = msg_send![parent, superview];
                let root_point: NSPoint = msg_send![parent, convertPoint: point, toView: root];
                let hit: *mut AnyObject = msg_send![parent, hitTest: root_point];
                assert_eq!(
                    hit, indicator.0,
                    "detail scrollbar must receive pointer events through the panel drag surface"
                );
            }
            let horizontal = DETAIL_HORIZONTAL_SCROLL_INDICATOR
                .lock()
                .unwrap()
                .unwrap()
                .0;
            let horizontal_frame: NSRect = msg_send![horizontal, frame];
            let scroll_frame: NSRect = msg_send![no_wrap_scroll, frame];
            assert!(
                horizontal_frame.origin.y >= scroll_frame.origin.y + scroll_frame.size.height,
                "horizontal scrollbar must sit below the content viewport"
            );

            // Restore the default soft-wrap state before checking full layout and vertical bounds.
            let no_wrap_button = detail_wrap_button(detail_content);
            assert!(
                !no_wrap_button.is_null(),
                "rebuilt code detail must retain its wrap button"
            );
            // The hit test for the state the defect lived in: this switch was built by the rebuild
            // that turning it OFF caused, and it is off now. A chip added above it swallowed its
            // clicks while `performClick:` kept working, so the hit test is the only evidence that
            // a real click reaches it -- and it must be taken here, after the rebuild, not on the
            // first-created switch.
            {
                let container: *mut AnyObject = msg_send![no_wrap_button, superview];
                let hit: *mut AnyObject =
                    msg_send![container, hitTest: detail_hit_in_switch(no_wrap_button)];
                assert_eq!(
                    hit, no_wrap_button,
                    "after the rebuild that turning it off caused, a click must still reach the switch"
                );
            }
            let _: () = msg_send![no_wrap_button, performClick: std::ptr::null::<AnyObject>()];
            let detail_scroll = DETAIL_SCROLL_VIEW
                .lock()
                .unwrap()
                .expect("wrapped detail must rebuild its scroll view")
                .0;
            let detail_clip: *mut AnyObject = msg_send![detail_scroll, contentView];
            let (min_y, max_y) =
                detail_scroll_range(detail_scroll).expect("detail must have a legal range");
            assert!(max_y > min_y, "long detail must overflow");
            let opened_bounds: NSRect = msg_send![detail_clip, bounds];
            assert_eq!(
                opened_bounds.origin.y, min_y,
                "detail must open at its real top"
            );
            let has_scroller: bool = msg_send![detail_scroll, hasVerticalScroller];
            let has_horizontal_scroller: bool = msg_send![detail_scroll, hasHorizontalScroller];
            let autohides: bool = msg_send![detail_scroll, autohidesScrollers];
            let scroller_style: isize = msg_send![detail_scroll, scrollerStyle];
            let elasticity: isize = msg_send![detail_scroll, verticalScrollElasticity];
            let detail_text = (*DETAIL_TEXT_VIEW.lock().unwrap())
                .expect("wrapped detail must retain its text view")
                .0;
            let layout: *mut AnyObject = msg_send![detail_text, layoutManager];
            let noncontiguous: bool = msg_send![layout, allowsNonContiguousLayout];
            let background: bool = msg_send![layout, backgroundLayoutEnabled];
            assert!(
                !has_scroller,
                "detail must disable the native vertical scroller"
            );
            assert!(
                !has_horizontal_scroller,
                "soft-wrap detail must not use a horizontal scroller"
            );
            assert!(
                autohides,
                "detail keeps native scroller auto-hide enabled as a defensive fallback"
            );
            assert_eq!(scroller_style, 1, "detail must use overlay scrollers");
            // 0 = NSScrollElasticityAutomatic: endpoint rubber banding is native; the
            // bounds notification must never rewrite the clip view (hard-clamping fights
            // momentum and twitches the scrollbar).
            assert_eq!(
                elasticity, 0,
                "detail must keep native automatic rubber-band elasticity"
            );
            assert!(!noncontiguous, "detail layout must be contiguous");
            assert!(!background, "detail background layout must be disabled");
            // The bounds callback may update only the capsule, never the clip view. Some
            // macOS versions synchronously clamp setBoundsOrigin, so compare the actual
            // origin before and after the callback instead of assuming overscroll can always
            // be constructed.
            let _: () = msg_send![
                detail_clip,
                setBoundsOrigin: NSPoint::new(opened_bounds.origin.x, min_y - 30.0)
            ];
            let top_before_callback: NSRect = msg_send![detail_clip, bounds];
            detail_scroll_indicator_bounds_changed(
                observer() as *mut c_void,
                sel!(detailScrollIndicatorBoundsChanged:),
                std::ptr::null_mut(),
            );
            let top_bounds: NSRect = msg_send![detail_clip, bounds];
            assert_eq!(
                top_bounds.origin.y, top_before_callback.origin.y,
                "top bounds callback must not rewrite the clip view"
            );
            let _: () = msg_send![
                detail_clip,
                setBoundsOrigin: NSPoint::new(opened_bounds.origin.x, max_y + 30.0)
            ];
            let bottom_before_callback: NSRect = msg_send![detail_clip, bounds];
            detail_scroll_indicator_bounds_changed(
                observer() as *mut c_void,
                sel!(detailScrollIndicatorBoundsChanged:),
                std::ptr::null_mut(),
            );
            let bottom_bounds: NSRect = msg_send![detail_clip, bounds];
            assert_eq!(
                bottom_bounds.origin.y, bottom_before_callback.origin.y,
                "bottom bounds callback must not rewrite the clip view"
            );
            scroll_detail_to_top(detail_scroll);
            // Left: pin the selected entry while the detail stays open and follows its new row.
            let pinned_text = {
                let sel_idx = super::picker_selection();
                let hist = CLIP_HISTORY.lock().unwrap();
                mapped_index(sel_idx)
                    .and_then(|h| hist.get(h))
                    .map(|e| e.text.clone())
            };
            let ev = make_key_event(123);
            container_key_down(c.0 as *mut c_void, sel!(keyDown:), ev as *mut c_void);
            assert!(
                super::detail_visible(),
                "left arrow must keep the detail panel open"
            );
            {
                let hist = CLIP_HISTORY.lock().unwrap();
                assert!(
                    pinned_text
                        .as_deref()
                        .is_some_and(|t| hist.iter().any(|e| e.pinned && e.text == t)),
                    "left arrow must pin the selected entry"
                );
            }
            // Right with the detail open: close the detail panel.
            let ev = make_key_event(124);
            container_key_down(c.0 as *mut c_void, sel!(keyDown:), ev as *mut c_void);
            assert!(
                !super::detail_visible(),
                "right arrow must close the detail when it is open"
            );
            // Reopen with →, then close with → again to cover the detail toggle path.
            let ev = make_key_event(124);
            container_key_down(c.0 as *mut c_void, sel!(keyDown:), ev as *mut c_void);
            assert!(super::detail_visible());
            let ev = make_key_event(124);
            container_key_down(c.0 as *mut c_void, sel!(keyDown:), ev as *mut c_void);
            assert!(
                !super::detail_visible(),
                "right arrow must close the detail when it is open"
            );
            // Esc with the detail open: level one closes the detail; the picker stays.
            let ev = make_key_event(124);
            container_key_down(c.0 as *mut c_void, sel!(keyDown:), ev as *mut c_void);
            assert!(super::detail_visible());
            let ev = make_key_event(53);
            container_key_down(c.0 as *mut c_void, sel!(keyDown:), ev as *mut c_void);
            assert!(!super::detail_visible(), "Esc must close the detail first");
        }
        // A short document must remain visible as well: a long document can intersect the
        // viewport even when an incorrect inherited bounds origin clips an entire short one.
        let short_index = {
            let history = CLIP_HISTORY.lock().unwrap();
            with_clipboard_ui(|ui| {
                ui.filtered.iter().position(|&index| {
                    history
                        .get(index)
                        .is_some_and(|entry| entry.text == "banana bread")
                })
            })
        }
        .expect("the short-text fixture must remain available");
        super::set_picker_selection(short_index);
        rebuild_rows();
        super::picker::show_detail_for_sel();
        assert_detail_uses_picker_panel();
        let short_text = (*DETAIL_TEXT_VIEW.lock().unwrap())
            .expect("short detail needs a text view")
            .0;
        let short_string: *mut AnyObject = msg_send![short_text, string];
        assert_eq!(nsstring_to_rust(short_string), "banana bread");
        assert_short_detail_text_paints(short_text);
        super::hide_detail();
        // Image entry: locate its display index, → expands it -> the lazy .detail preview is
        // generated and cached.
        let img_h = {
            let hist = CLIP_HISTORY.lock().unwrap();
            hist.iter().position(|e| e.image.is_some())
        };
        if let Some(h_idx) = img_h {
            let d_idx = super::with_clipboard_ui(|ui| ui.filtered.iter().position(|&h| h == h_idx));
            if let Some(d_idx) = d_idx {
                super::set_picker_selection(d_idx);
                rebuild_rows();
                let c_opt = *PICKER_CONTAINER.lock().unwrap();
                if let Some(c) = c_opt {
                    let ev = make_key_event(124);
                    container_key_down(c.0 as *mut c_void, sel!(keyDown:), ev as *mut c_void);
                    assert!(super::detail_visible(), "image detail must open");
                    // The hi-res detail image is generated on a worker; allow a short window
                    // for disk delivery so asynchronous work is not mistaken for a UI failure.
                    for _ in 0..20 {
                        if cache_read_detail_preview(tiny_hash).is_some() {
                            break;
                        }
                        std::thread::sleep(std::time::Duration::from_millis(25));
                    }
                    assert!(
                        cache_read_detail_preview(tiny_hash).is_some(),
                        "the lazy .detail preview must be generated on first open"
                    );
                }
            }
        }
    }
    // QR badge lifecycle under virtualization and row deletion. These fixtures intentionally
    // replace the smoke history near the end: scrolling far enough must unmaterialize the QR row
    // without leaving its badge behind, and deleting the row above it in a fully materialized
    // small list must retag the surviving badge rather than leaving it bound to the deleted row.
    unsafe {
        let container = (*PICKER_CONTAINER.lock().unwrap())
            .expect("picker container")
            .0;
        {
            let mut hist = CLIP_HISTORY.lock().unwrap();
            hist.clear();
            for index in 0..48 {
                record_text(
                    &mut hist,
                    &format!("qr virtualization filler {index:02}"),
                    "Ghostty",
                    "com.mitchellh.ghostty",
                    80,
                );
            }
            let tiny = tiny_image_entry(Some(vec!["https://example.com/qr-smoke".to_string()]));
            record_image(&mut hist, &tiny, "Safari", "com.apple.Safari", 80);
        }
        clear_search();
        *CLIP_FILTER.lock().unwrap() = ClipFilter::All;
        rebuild_rows();
        assert_eq!(barcode_badge_tags(container), vec![0]);
        let document_h: f64 = {
            let frame: NSRect = msg_send![container, frame];
            frame.size.height
        };
        let clip: *mut AnyObject = msg_send![container, superview];
        let clip_h: f64 = {
            let bounds: NSRect = msg_send![clip, bounds];
            bounds.size.height
        };
        let bottom = (document_h - clip_h).max(0.0);
        let _: () = msg_send![container, scrollPoint: NSPoint::new(0.0, bottom)];
        detail::sync_visible_rows();
        assert!(
            barcode_badge_tags(container).is_empty(),
            "scrolling the QR row out of the overscan must remove its badge with the row"
        );
        let _: () = msg_send![container, scrollPoint: NSPoint::new(0.0, 0.0)];
        detail::sync_visible_rows();
        assert_eq!(
            barcode_badge_tags(container),
            vec![0],
            "scrolling back must materialize exactly one badge again"
        );

        {
            let mut hist = CLIP_HISTORY.lock().unwrap();
            hist.clear();
            record_text(
                &mut hist,
                "below the qr row",
                "Ghostty",
                "com.mitchellh.ghostty",
                80,
            );
            let tiny = tiny_image_entry(Some(vec!["https://example.com/qr-smoke".to_string()]));
            record_image(&mut hist, &tiny, "Safari", "com.apple.Safari", 80);
            record_text(
                &mut hist,
                "temporary row before the qr row",
                "Ghostty",
                "com.mitchellh.ghostty",
                80,
            );
        }
        rebuild_rows();
        assert_eq!(
            barcode_badge_tags(container),
            vec![1],
            "the QR row starts below the temporary row"
        );
        let first_row = row_view_for_display_index(0).expect("the temporary row is materialized");
        delete_entry_cb(
            row_target() as *mut c_void,
            sel!(deleteEntry:),
            first_row.del.0 as *mut c_void,
        );
        assert_eq!(
            barcode_badge_tags(container),
            vec![0],
            "deleting the row above must move exactly one badge to display row zero"
        );
    }

    // Empty-state placement: the hint's vertical center and the document height are derived from
    // the live viewport, but the row cache key carries no geometry and the clear actions rebuild in
    // place without resizing the panel. Reproduces the reported "empty picker with no hint and a
    // phantom scrollbar": drop the fixtures while the panel is still tall, then summon (which
    // shrinks it to the minimal height) and require the hint to be re-centered inside the viewport.
    unsafe {
        {
            let mut hist = CLIP_HISTORY.lock().unwrap();
            remove_history_scope(&mut hist, true, ClipFilter::All, "");
        }
        clear_search();
        *CLIP_FILTER.lock().unwrap() = ClipFilter::All;
        rebuild_rows();
        hide_picker();
        show_picker();
        assert!(
            empty_state_layout_is_sane(),
            "the empty-state hint must be re-centered inside the summoned viewport"
        );
    }
    // Storage-failure notice: an unavailable session records nothing, so the copy belongs in the
    // empty-state hint -- and the panel must say why instead of looking like an unused history.
    unsafe {
        let empty_hint_text = || -> Option<String> {
            let label = (*EMPTY_STATE_VIEW.lock().unwrap())?.0;
            if label.is_null() {
                return None;
            }
            let hidden: bool = msg_send![label, isHidden];
            if hidden {
                return None;
            }
            Some(crate::ffi::nsstring_to_rust(msg_send![label, stringValue]))
        };
        // The button that offers the way out exists exactly while the storage is unavailable, sits
        // centred under the sentence, and carries the action that re-reads the key.
        let action_button = || -> Option<*mut AnyObject> {
            let button = (*EMPTY_STATE_ACTION.lock().unwrap())?.0;
            (!button.is_null() && !msg_send![button, isHidden]).then_some(button)
        };
        // 1) Healthy and empty: the ordinary empty text, and no way-out button.
        super::storage::set_ready(super::keyring::test_key());
        rebuild_rows();
        assert_eq!(
            empty_hint_text(),
            Some(t("clipboard.empty")),
            "a healthy empty history must show the ordinary empty text"
        );
        assert!(
            action_button().is_none(),
            "a healthy empty history must not offer keychain access"
        );

        // 2) Unavailable and empty: the hint carries the copy instead.
        super::storage::set_unavailable(super::keyring::KeyUnavailable::Simulated);
        let unavailable_copy = super::unavailable_copy().expect("the storage is unavailable here");
        rebuild_rows();
        assert_eq!(
            empty_hint_text(),
            Some(unavailable_copy),
            "an unavailable storage must say so in the empty-state hint"
        );

        // 2b) The button appears, centred, below the hint.
        let button = action_button().expect("an unavailable storage must offer the way out");
        {
            let frame: NSRect = msg_send![button, frame];
            let title: *mut AnyObject = msg_send![button, title];
            let title = crate::ffi::nsstring_to_rust(title);
            let action: objc2::runtime::Sel = msg_send![button, action];
            let hint = (*EMPTY_STATE_VIEW.lock().unwrap())
                .expect("the hint exists")
                .0;
            let hint_frame: NSRect = msg_send![hint, frame];
            assert_eq!(
                title,
                t("clipboard.grant_keychain_access"),
                "the button must name the action it performs"
            );
            assert_eq!(
                action,
                sel!(retryKeychainAccess:),
                "the button must re-read the key"
            );
            assert!(
                (frame.origin.x + frame.size.width / 2.0
                    - super::picker::picker_list_width() / 2.0)
                    .abs()
                    <= 0.5,
                "the button must be centred in the panel (x {} w {})",
                frame.origin.x,
                frame.size.width
            );
            // Flipped coordinates: the hint's top edge is its origin.y, and the button must start
            // below it.
            assert!(
                frame.origin.y >= hint_frame.origin.y + hint_frame.size.height,
                "the button must sit under the sentence (button top {} hint bottom {})",
                frame.origin.y,
                hint_frame.origin.y + hint_frame.size.height
            );
        }

        // 2c) Unavailable with records somehow present: the sentence still wins (the panel must not
        //     list records next to a notice that says nothing can be recorded), and the button stays
        //     with it.
        {
            let mut hist = CLIP_HISTORY.lock().unwrap();
            record_text(&mut hist, "row while unavailable", "", "", 50);
        }
        rebuild_rows();
        assert_eq!(
            empty_hint_text(),
            super::unavailable_copy(),
            "the failure sentence outranks a stale row"
        );
        assert!(
            action_button().is_some(),
            "the way out stays offered while the storage is unavailable"
        );

        // 3) Recovery through the button (a successful key read) lands on a NON-empty list: the
        //    empty-state layout is skipped then, so the rebuild itself has to hide the button -- the
        //    defect this asserts was found in review.
        super::storage::set_ready(super::keyring::test_key());
        rebuild_rows();
        assert_eq!(
            empty_hint_text(),
            None,
            "a non-empty list has no hint to render"
        );
        assert!(
            action_button().is_none(),
            "a recovered, non-empty list must not keep the way-out button over its rows"
        );

        // 4) And with the list emptied again, the ordinary empty text returns.
        {
            let mut hist = CLIP_HISTORY.lock().unwrap();
            hist.clear();
        }
        rebuild_rows();
        assert_eq!(empty_hint_text(), Some(t("clipboard.empty")));
        assert!(
            action_button().is_none(),
            "a healthy session must not offer keychain access"
        );
    }
    // A hi-res preview that finished generating before a discard must not be delivered: the slot
    // carries the generation it was generated in, and the main-thread consumer refuses a stale one
    // (the worker stores through the same check, so neither end of the pipe can resurrect a deleted
    // entry's preview).
    {
        // Both axes stale: a discard is only one of the ways a preview loses its right to be shown.
        let stale = super::cache_generation().wrapping_sub(1);
        *DETAIL_PENDING_HD.lock().unwrap() = Some((12345, stale, 0, vec![1, 2, 3]));
        detail_preview_ready(
            std::ptr::null_mut(),
            sel!(detailPreviewReady:),
            std::ptr::null_mut(),
        );
        assert!(
            DETAIL_PENDING_HD.lock().unwrap().is_none(),
            "a preview generated before a discard must be refused and released"
        );
    }
    // Switch-off versus queued image work (the reviewer's scenario: copy an image, turn the feature
    // off immediately). Recording hands the original bytes to a background cache job; discarding the
    // history must invalidate those jobs and wait out a write in flight, or the file comes back
    // after the wipe. The wait below gives the worker time to run a stale job if the generation
    // guard is missing.
    {
        // Its own payload, so the fixture image above cannot mask the result.
        let bytes = std::sync::Arc::new(b"switch-off-during-queue".to_vec());
        let hash = crate::hash::fnv1a64(&bytes);
        super::schedule_image_cache_write(
            hash,
            Some(bytes.clone()),
            std::sync::Arc::new(bytes.as_ref().clone()),
            None,
            true,
        );
        super::clear_history_state();
        assert!(
            !super::clip_image_path(hash).exists(),
            "discarding the history must not leave the image cache behind"
        );
        std::thread::sleep(std::time::Duration::from_millis(300));
        assert!(
            !super::clip_image_path(hash).exists(),
            "a job queued before the discard must not recreate the cache file"
        );
        // Files only: in a smoke run the harness keeps the history file in a subdirectory of the
        // cache directory, and the wipe removes files, not directories.
        let leftovers: Vec<String> = std::fs::read_dir(super::clip_image_cache_dir())
            .map(|entries| {
                entries
                    .flatten()
                    .filter(|entry| entry.path().is_file())
                    .map(|entry| entry.file_name().to_string_lossy().to_string())
                    .collect()
            })
            .unwrap_or_default();
        assert!(
            leftovers.is_empty(),
            "the image cache must be empty after a discard, found {leftovers:?}"
        );
    }
    // The header's settings button: run the action the live button targets and require the whole
    // promise -- the panel goes away, and the settings window lands on the clipboard page. It starts on
    // a DIFFERENT page, because a sidebar already sitting on the target page cannot tell a button that
    // navigated from one whose action did nothing.
    //
    // A1 rather than A2: opening the settings window fronts the app, which the focus-safe A2 scenarios
    // must not do, while the button's existence, frame, visibility and action selector are asserted on
    // the live view tree by `assert_header_controls_are_live` above.
    {
        crate::settings::show_settings_page(0);
        assert_eq!(
            crate::settings::e2e_selected_sidebar(),
            0,
            "the settings window must start on the General page"
        );
        show_picker();
        super::notifications::open_clipboard_settings(
            std::ptr::null_mut(),
            sel!(openClipboardSettings:),
            std::ptr::null_mut(),
        );
        assert!(
            !super::picker_is_visible(),
            "opening the settings page must take the panel down"
        );
        assert_eq!(
            crate::settings::e2e_selected_sidebar(),
            crate::settings::SETTINGS_CLIPBOARD_PAGE_INDEX,
            "the settings button must park the sidebar on the clipboard page"
        );
        // Whether the window APPEARED on that page (rather than being switched to it afterwards) is asserted
        // by the app-reopen smoke: this process never runs the lifecycle that presents it, so the page it
        // appears on is not observable here (the presented-page static stays unset).
        // The settings *window* being on screen is asserted by the app-reopen smoke instead: this
        // process never ran the lifecycle that builds it, so `isVisible` here would test the harness,
        // not the button. What this process uniquely owns is the panel half (above) and that the
        // navigation parks the sidebar on the page the header promises.
    }
    hide_picker();
    true
}

/// Build an arrow-key NSEvent (for the smoke run).
/// A point inside `button`, in its SUPERVIEW's coordinates: three quarters across, mid-height --
/// where the knob sits when the switch is on, and empty track when it is off. The off state is the
/// one a chip drawn over the switch used to swallow invisibly.
unsafe fn detail_hit_in_switch(button: *mut AnyObject) -> NSPoint {
    let frame: NSRect = msg_send![button, frame];
    NSPoint::new(
        frame.origin.x + frame.size.width * 0.75,
        frame.origin.y + frame.size.height / 2.0,
    )
}
unsafe fn make_key_event(keycode: u16) -> *mut AnyObject {
    make_key_event_with_modifiers(keycode, 0)
}

/// Build an NSEvent with modifier flags for smoke tests.
unsafe fn make_key_event_with_modifiers(keycode: u16, modifiers: u64) -> *mut AnyObject {
    let chars = make_nsstring("x");
    // keyEventWithType: takes NSEventType (unsigned long), location, modifierFlags, timestamp,
    // windowNumber (NSInteger), context, characters, charactersIgnoringModifiers, isARepeat,
    // keyCode (unsigned short).
    let ev: *mut AnyObject = msg_send![
        class!(NSEvent),
        keyEventWithType: 10u64,
        location: NSPoint::new(0.0, 0.0),
        modifierFlags: modifiers,
        timestamp: 0.0f64,
        windowNumber: 0isize,
        context: std::ptr::null::<AnyObject>(),
        characters: chars,
        charactersIgnoringModifiers: chars,
        isARepeat: false,
        keyCode: keycode
    ];
    CFRelease(chars as *const c_void);
    ev
}
