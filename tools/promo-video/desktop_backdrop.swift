import Cocoa

// Temporary opaque surface used only by the promo recorder. It sits above wallpaper, desktop
// icons and widgets, but below normal application windows, so snapping and Show Desktop expose a
// neutral backdrop instead of the machine owner's personal desktop. The process exits on its own
// after the requested number of seconds.

final class BackdropWindow: NSWindow {
    // Even a borderless NSWindow is normally clamped to the visible frame, which leaves a window-like
    // inset below the menu bar. The backdrop is pretending to be the desktop, so it must keep the
    // exact screen frame; the menu bar still draws above it because the window level is far lower.
    override func constrainFrameRect(_ frameRect: NSRect, to screen: NSScreen?) -> NSRect {
        frameRect
    }
}

final class BackdropView: NSView {
    private let wallpaper = NSImage(contentsOfFile: "/System/Library/Desktop Pictures/Sonoma.heic")

    override func draw(_ dirtyRect: NSRect) {
        if let wallpaper {
            // Aspect-fill the bundled macOS wallpaper. The real desktop remains covered, but Show
            // Desktop now reads as a desktop instead of an empty placeholder.
            let scale = max(bounds.width / wallpaper.size.width, bounds.height / wallpaper.size.height)
            let size = NSSize(width: wallpaper.size.width * scale, height: wallpaper.size.height * scale)
            let rect = NSRect(
                x: (bounds.width - size.width) / 2,
                y: (bounds.height - size.height) / 2,
                width: size.width,
                height: size.height
            )
            wallpaper.draw(in: rect, from: .zero, operation: .sourceOver, fraction: 1)
            return
        }
        let top = NSColor(calibratedRed: 0.955, green: 0.96, blue: 0.97, alpha: 1)
        let bottom = NSColor(calibratedRed: 0.86, green: 0.875, blue: 0.90, alpha: 1)
        NSGradient(starting: top, ending: bottom)?.draw(in: bounds, angle: -90)
    }
}

let app = NSApplication.shared
app.setActivationPolicy(.accessory)

let screen = NSScreen.main?.frame ?? NSRect(x: 0, y: 0, width: 1470, height: 956)
let window = BackdropWindow(contentRect: screen, styleMask: .borderless, backing: .buffered, defer: false)
// macOS places desktop widgets one level above the desktop-icon surface (measured on macOS 26:
// icons -2147483603, widgets -2147483601). Sit above both while remaining far below normal windows
// at level 0.
window.level = NSWindow.Level(rawValue: Int(CGWindowLevelForKey(.desktopIconWindow)) + 3)
window.contentView = BackdropView(frame: NSRect(origin: .zero, size: screen.size))
window.isOpaque = true
window.hasShadow = false
window.ignoresMouseEvents = true
window.isExcludedFromWindowsMenu = true
// Stationary is the bit that keeps Exposé/Show Desktop from shuffling this window away with the
// ordinary application windows; canJoinAllSpaces merely prevents a space-change edge case while
// the short recording is in progress.
window.collectionBehavior = [.canJoinAllSpaces, .stationary, .ignoresCycle]
window.orderFrontRegardless()

let seconds = CommandLine.arguments.count > 1 ? Int(CommandLine.arguments[1]) ?? 75 : 75
RunLoop.current.run(until: Date(timeIntervalSinceNow: TimeInterval(seconds)))
