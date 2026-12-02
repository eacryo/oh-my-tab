//! Development-only controlled backdrops for the A2 pixel instruments.
//!
//! `--panel-backdrop=black|white|gray|#RRGGBB` pins a solid window behind the panels so their material
//! samples a known tone instead of the desktop. A solid tone cannot answer "is the material still
//! blurring?": both a blur and an opaque fill leave a flat surface where a texture used to be, and a
//! measurement on a flat tone therefore cannot tell the two apart.
//!
//! `--panel-backdrop=texture` paints a square-wave ladder instead. Its coarse bars (32/64px) survive a
//! blur while its fine bars (1-8px) do not, so a blurred surface keeps the ladder's *low*-frequency
//! structure and loses its high-frequency energy; a surface covered by a fill keeps neither. The A2
//! instrument (`scripts/e2e/lib/png_stats.py --hf-retention`) reads exactly that difference, and
//! `panel-contrast.sh` uses it as the gate that a hierarchy change must not break the blur.
//! `--panel-backdrop=image:/absolute/path` supplies a reference image at a level below floating panels.
//! Every controlled backdrop ignores mouse events itself and is paired with a small floating close control:
//! the fixture may cover the screen for a measurement, but it must never strand the user without a visible
//! way out.

use objc2::runtime::{AnyObject, Sel};
use objc2::{class, msg_send, sel};
use objc2_foundation::{NSPoint, NSRect, NSSize};
use std::ffi::c_void;
use std::sync::{Mutex, OnceLock};

use crate::ffi::{
    layer_set_contents, layer_set_contents_scale, CFRelease, CGBitmapContextCreate,
    CGBitmapContextCreateImage, CGBitmapContextGetData, CGColorSpaceCreateDeviceRGB,
};

static BACKDROP_WINDOWS: Mutex<Vec<usize>> = Mutex::new(Vec::new());
static CLOSE_WINDOW: Mutex<Option<usize>> = Mutex::new(None);

fn close_button_class() -> *mut AnyObject {
    static CLASS: OnceLock<crate::ffi::StaticClass> = OnceLock::new();
    crate::ffi::StaticClass::register_once(&CLASS, c"OhMyTabDevBackdropCloseButton", || {
        crate::ffi::build_class(
            c"OhMyTabDevBackdropCloseButton",
            class!(NSButton),
            |builder| unsafe {
                builder.add_method::<AnyObject, _>(
                    sel!(closeDevBackdrop:),
                    close_dev_backdrop as unsafe extern "C" fn(*mut AnyObject, Sel, *mut AnyObject),
                );
            },
        )
    })
    .0 as *mut AnyObject
}

unsafe extern "C" fn close_dev_backdrop(_self: *mut AnyObject, _cmd: Sel, _sender: *mut AnyObject) {
    crate::callback_guard::void("close_dev_backdrop", || unsafe {
        let windows = std::mem::take(&mut *BACKDROP_WINDOWS.lock().unwrap());
        for window in windows {
            let window = window as *mut AnyObject;
            let _: () = msg_send![window, close];
            // `releasedWhenClosed` stays false so the close action itself controls the lifetime: the
            // fixture windows are alloc/init creations, and dropping this creation reference releases
            // their full-screen texture or image with them.
            crate::ffi::release_obj(window);
        }
        // Keep the close control's one allocation alive for the process lifetime: `close` would hide
        // it without releasing it (`releasedWhenClosed` is false), so dropping the pointer here would
        // leak every fixture launch in a long-running development instance.
        if let Some(window) = *CLOSE_WINDOW.lock().unwrap() {
            let _: () =
                msg_send![window as *mut AnyObject, orderOut: std::ptr::null::<AnyObject>()];
        }
    });
}

/// Show the small floating close control for every controlled backdrop. The backdrop itself ignores
/// mouse events, so this separate window is the one visible and clickable escape hatch.
unsafe fn show_close_control(screen_frame: NSRect) {
    let size = NSSize::new(150.0, 30.0);
    let origin = NSPoint::new(
        screen_frame.origin.x + screen_frame.size.width - size.width - 18.0,
        screen_frame.origin.y + screen_frame.size.height - size.height - 18.0,
    );
    let frame = NSRect::new(origin, size);
    if let Some(window) = *CLOSE_WINDOW.lock().unwrap() {
        let _: () = msg_send![window as *mut AnyObject, setFrame: frame, display: true];
        let _: () = msg_send![window as *mut AnyObject, orderFrontRegardless];
        return;
    }
    let window: *mut AnyObject = msg_send![class!(NSWindow), alloc];
    let window: *mut AnyObject =
        msg_send![window, initWithContentRect: frame, styleMask: 0u64, backing: 2u64, defer: false];
    let _: () = msg_send![window, setOpaque: false];
    let _: () = msg_send![window, setLevel: 3isize];
    let _: () = msg_send![window, setReleasedWhenClosed: false];
    let _: () = msg_send![window, setHidesOnDeactivate: false];
    let clear: *mut AnyObject = msg_send![class!(NSColor), clearColor];
    let _: () = msg_send![window, setBackgroundColor: clear];
    let content: *mut AnyObject = msg_send![window, contentView];
    let button: *mut AnyObject = msg_send![close_button_class(), alloc];
    let button: *mut AnyObject = msg_send![
        button,
        initWithFrame: NSRect::new(NSPoint::new(0.0, 0.0), size)
    ];
    let title = crate::ffi::make_nsstring(&crate::i18n::t("dev_backdrop.close"));
    let _: () = msg_send![button, setTitle: title];
    crate::ffi::CFRelease(title as *const c_void);
    let _: () = msg_send![button, setTarget: button];
    let _: () = msg_send![button, setAction: sel!(closeDevBackdrop:)];
    let _: () = msg_send![content, addSubview: button];
    crate::ffi::release_obj(button);
    let _: () = msg_send![window, orderFrontRegardless];
    *CLOSE_WINDOW.lock().unwrap() = Some(window as usize);
}

/// Register a controlled backdrop and expose its visible close control.
pub(crate) unsafe fn register_window(window: *mut AnyObject, screen_frame: NSRect) {
    BACKDROP_WINDOWS.lock().unwrap().push(window as usize);
    show_close_control(screen_frame);
}

/// Bar widths in device pixels, alternating white/black and repeating.
///
/// Every bar's edge is 1-2px detail, so a blur removes the high-frequency energy whatever the bar width is;
/// that is what the `hf` band reads. The range is set by the *control* region instead: it is the only region
/// that is unblurred, it lives in the window's padding (64pt at most), and it needs several bars to have any
/// variance at all -- 1-8px bars give it plenty, and the widest bar the instrument's `lf` band could still
/// see through this material's blur (measured: a live blur leaves lf_control inflated, so `blurred` and
/// `covered` are not separable on this ladder) is a question the translucency check in
/// `scripts/e2e/panel-edge.sh` answers directly instead.
const BARS: [usize; 7] = [1, 2, 4, 8, 16, 32, 64];

/// `kCGImageAlphaPremultipliedLast`, i.e. R,G,B,A in memory order (`thumbnail.rs` uses the same value
/// through its own constant).
const BITMAP_PREMULTIPLIED_LAST: u32 = 1;

/// Pure: the ladder's luminance at horizontal device pixel `x`. Kept free of AppKit so the pattern the
/// A2 instrument measures is pinned by a unit test rather than by whatever the drawing code happens to
/// produce.
pub(crate) fn luminance_at(x: usize) -> u8 {
    let cycle = 2 * BARS.iter().sum::<usize>();
    let mut offset = x % cycle;
    let mut white = true;
    for width in BARS.iter().chain(BARS.iter()) {
        if offset < *width {
            return if white { 255 } else { 0 };
        }
        offset -= *width;
        white = !white;
    }
    0
}

/// Build the ladder as a +1 CGImageRef covering `size` points at `scale` device pixels per point.
/// The caller owns the returned image and releases it with `CFRelease`.
unsafe fn pattern_image(size: NSSize, scale: f64) -> *mut AnyObject {
    let width_px = ((size.width * scale).round() as usize).max(1);
    let height_px = ((size.height * scale).round() as usize).max(1);
    let stride = width_px * 4;
    let space = CGColorSpaceCreateDeviceRGB();
    if space.is_null() {
        return std::ptr::null_mut();
    }
    let context = CGBitmapContextCreate(
        std::ptr::null_mut(),
        width_px,
        height_px,
        8,
        stride,
        space,
        BITMAP_PREMULTIPLIED_LAST,
    );
    CFRelease(space);
    if context.is_null() {
        return std::ptr::null_mut();
    }
    let data = CGBitmapContextGetData(context) as *mut u8;
    if !data.is_null() {
        // The ladder has no vertical structure, so one row is built and blitted down: the buffer is
        // width*height*4 bytes (about 59 MB on a 5K display at 2x), which is worth not touching twice.
        let mut row = vec![0u8; stride];
        for x in 0..width_px {
            let level = luminance_at(x);
            row[x * 4] = level;
            row[x * 4 + 1] = level;
            row[x * 4 + 2] = level;
            row[x * 4 + 3] = 0xFF;
        }
        for y in 0..height_px {
            std::ptr::copy_nonoverlapping(row.as_ptr(), data.add(y * stride), stride);
        }
    }
    let image = CGBitmapContextCreateImage(context);
    CFRelease(context as *const c_void);
    image as *mut AnyObject
}

/// Show the ladder across the whole screen at the normal window level, i.e. below every panel (they sit
/// at `normal + 3`), so the material samples the ladder rather than the desktop.
pub(crate) unsafe fn show_texture() {
    let screen: *mut AnyObject = msg_send![class!(NSScreen), mainScreen];
    let frame: NSRect = msg_send![screen, frame];
    let scale: f64 = msg_send![screen, backingScaleFactor];
    let window: *mut AnyObject = msg_send![class!(NSWindow), alloc];
    let window: *mut AnyObject =
        msg_send![window, initWithContentRect: frame, styleMask: 0u64, backing: 2u64, defer: false];
    let _: () = msg_send![window, setOpaque: true];
    let _: () = msg_send![window, setIgnoresMouseEvents: true];
    let _: () = msg_send![window, setReleasedWhenClosed: false];
    let content: *mut AnyObject = msg_send![window, contentView];
    let _: () = msg_send![content, setWantsLayer: true];
    let layer: *mut AnyObject = msg_send![content, layer];
    if !layer.is_null() {
        // The image is exactly bounds*scale pixels and the layer's contentsScale is the display's, so
        // one image pixel is one device pixel: the bar widths the instrument measures are the bar widths
        // `luminance_at` produced, with no resampling in between.
        let image = pattern_image(frame.size, scale);
        if !image.is_null() {
            layer_set_contents(layer, image as *mut c_void);
            layer_set_contents_scale(layer, scale);
            CFRelease(image as *const c_void);
        }
    }
    register_window(window, frame);
    let _: () = msg_send![window, orderFrontRegardless];
    crate::log_info!(
        "[dev-backdrop] controlled texture backdrop up ({}x{} px at scale {scale})",
        (frame.size.width * scale).round() as i64,
        (frame.size.height * scale).round() as i64
    );
}

/// Place a reference image below floating panels without activating another application.
pub(crate) unsafe fn show_image(path: &str) {
    let name = crate::ffi::make_nsstring(path);
    let image: *mut AnyObject = msg_send![class!(NSImage), alloc];
    let image: *mut AnyObject = msg_send![image, initWithContentsOfFile: name];
    crate::ffi::CFRelease(name as *const c_void);
    if image.is_null() {
        crate::log_info!("[dev-backdrop] image could not be loaded");
        return;
    }
    let screen: *mut AnyObject = msg_send![class!(NSScreen), mainScreen];
    let frame: NSRect = msg_send![screen, frame];
    let window: *mut AnyObject = msg_send![class!(NSWindow), alloc];
    let window: *mut AnyObject = msg_send![window, initWithContentRect: frame,
        styleMask: 0u64, backing: 2u64, defer: false];
    let _: () = msg_send![window, setReleasedWhenClosed: false];
    let _: () = msg_send![window, setLevel: 1isize];
    let _: () = msg_send![window, setIgnoresMouseEvents: true];
    let view: *mut AnyObject = msg_send![class!(NSImageView), alloc];
    let view: *mut AnyObject = msg_send![view, initWithFrame:
        NSRect::new(objc2_foundation::NSPoint::new(0.0, 0.0), frame.size)];
    let _: () = msg_send![view, setImage: image];
    let _: () = msg_send![view, setImageScaling: 1isize];
    let _: () = msg_send![window, setContentView: view];
    crate::ffi::release_obj(image);
    crate::ffi::release_obj(view);
    register_window(window, frame);
    let _: () = msg_send![window, orderFrontRegardless];
    crate::log_info!("[dev-backdrop] image backdrop up");
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The ladder must alternate every bar and repeat exactly once per cycle: the instrument's
    /// "blur alive" judgement rests on the coarse bars still being there, which a pattern that drifted
    /// (an odd cycle length, two same-polarity neighbours) would quietly break.
    #[test]
    fn ladder_alternates_every_bar_and_repeats_once_per_cycle() {
        let cycle = 2 * BARS.iter().sum::<usize>();
        assert_eq!(cycle, 254);

        let mut expected = Vec::new();
        let mut white = true;
        for _ in 0..2 {
            for width in BARS {
                let level = if white { 255 } else { 0 };
                expected.extend(std::iter::repeat_n(level, width));
                white = !white;
            }
        }
        assert_eq!(expected.len(), cycle);
        for (x, level) in expected.iter().enumerate() {
            assert_eq!(luminance_at(x), *level, "x={x}");
            assert_eq!(luminance_at(x + cycle), *level, "x={x} (second cycle)");
        }
    }

    /// A 1px bar has to exist: it is the finest detail a blur can be asked to destroy, and the control region
    /// (which is the only unblurred one) needs several bars inside its ~40pt to have any variance at all.
    #[test]
    fn finest_bar_is_one_pixel_wide() {
        assert_eq!(BARS[0], 1);
        assert_ne!(luminance_at(0), luminance_at(1));
    }
}
