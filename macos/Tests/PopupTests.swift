import AppKit
import WebKit

private var dismissals = 0
private func dismissed(_ reason: UInt32) { dismissals += 1 }

@main
enum PopupTests {
    static func main() throws {
        NSApplication.shared.setActivationPolicy(.accessory)
        let host = NSWindow(contentRect: NSRect(x: 0, y: 0, width: 370, height: 530),
                            styleMask: .borderless, backing: .buffered, defer: false)
        host.isReleasedWhenClosed = false
        let content = NSView(frame: host.contentLayoutRect)
        let parent = NSView(frame: content.bounds)
        let webview = WKWebView(frame: parent.bounds)
        webview.autoresizingMask = [.width, .height]
        parent.addSubview(webview)
        content.addSubview(parent)
        host.contentView = content
        let status = NSStatusBar.system.statusItem(withLength: NSStatusItem.variableLength)
        defer { NSStatusBar.system.removeStatusItem(status) }
        status.button?.title = "CR Test"
        pump()
        for _ in 0..<3 {
            let controller = try TrayPopover(window: host, dismiss: dismissed)
            // Tauri gets its native handle through contentView.window even while shown.
            assert(host.contentView === content && content.window === host)
            for _ in 0..<3 {
                try controller.show(from: status)
                pump()
                assert(controller.popover.isShown)
                assert(host.contentView === content && content.window === host)
                assert(webview.window === controller.popover.contentViewController?.view.window)
                assert(webview.window !== host)
                assert(webview.window?.collectionBehavior.contains(.fullScreenAuxiliary) == true)
                assert(webview.window?.collectionBehavior.contains(.canJoinAllApplications) == true)
                assert(webview.superview !== parent)
                assert(!host.isVisible)
                controller.close(notify: false)
                pump()
                assert(webview.superview === parent && webview.window === host)
                assert(webview.frame == parent.bounds)
                assert(webview.autoresizingMask == [.width, .height])
                assert(dismissals == 0)
            }
            controller.dispose()
            controller.dispose()
            assert(host.contentView === content && content.window === host)
            assert(webview.superview === parent && webview.window === host)
            assert(controller.popover.contentViewController == nil)
        }
        let controller = try TrayPopover(window: host, dismiss: dismissed)
        try controller.show(from: status)
        controller.popover.close()
        assert(webview.window === host)
        assert(dismissals == 0) // Native close must not destroy Tauri reentrantly.
        pump()
        assert(dismissals == 1)

        try controller.show(from: status)
        controller.popover.close()
        try controller.show(from: status)
        pump()
        assert(dismissals == 1) // A queued close must not dismiss a newly opened popover.
        controller.dispose()
        pump()
        assert(dismissals == 1 && webview.window === host)
        assert(host.contentView === content)
        print("Popover show/close/recreate preserves native host handles and restores the WebView")
    }

    static func pump() {
        RunLoop.main.run(until: Date(timeIntervalSinceNow: 0.1))
    }
}
