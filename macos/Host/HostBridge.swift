import AppKit
import FileProvider
import Foundation
import ServiceManagement
import OSLog
import Security
import WebKit
import UserNotifications
import UniformTypeIdentifiers

private final class ConflictNotifications: NSObject, UNUserNotificationCenterDelegate {
    static let shared = ConflictNotifications()

    func userNotificationCenter(_ center: UNUserNotificationCenter, willPresent notification: UNNotification,
                                withCompletionHandler completion: @escaping (UNNotificationPresentationOptions) -> Void) {
        completion([.banner, .list])
    }

    func userNotificationCenter(_ center: UNUserNotificationCenter, didReceive response: UNNotificationResponse,
                                withCompletionHandler completion: @escaping () -> Void) {
        DispatchQueue.main.async {
            if !NSWorkspace.shared.open(URL(string: "cloudreve://conflicts")!) {
                Logger(subsystem: "cloudreve.desktop", category: "notifications").error("Cannot open the conflict window")
            }
            completion()
        }
    }
}

private var trayPopovers: [ObjectIdentifier: TrayPopover] = [:]

private final class PopoverContentView: NSView {
    override func viewDidMoveToWindow() {
        super.viewDidMoveToWindow()
        guard let window = window else { return }
        // Configure the actual AppKit popover, not Tauri's hidden host window.
        // This runs before AppKit orders it into another app's full-screen Space.
        window.collectionBehavior.subtract([.primary, .auxiliary, .fullScreenPrimary,
            .fullScreenNone, .moveToActiveSpace, .managed, .stationary, .participatesInCycle])
        window.collectionBehavior.formUnion([.canJoinAllSpaces, .canJoinAllApplications,
            .fullScreenAuxiliary, .transient, .ignoresCycle])
    }
}

final class TrayPopover: NSObject, NSPopoverDelegate {
    let popover = NSPopover()
    private let content = PopoverContentView(frame: NSRect(x: 0, y: 0, width: 370, height: 530))
    private let webview: WKWebView
    private weak var originalParent: NSView?
    private var originalFrame: NSRect
    private var originalAutoresizingMask: NSView.AutoresizingMask
    private let dismiss: @convention(c) (UInt32) -> Void
    private var notifyOnClose = true
    private var disposed = false
    private var generation: UInt64 = 0
    private var closing: NSObjectProtocol?

    init(window: NSWindow, dismiss: @escaping @convention(c) (UInt32) -> Void) throws {
        guard let hostContent = window.contentView,
              let webview = Self.findWebview(hostContent),
              let parent = webview.superview else {
            throw popupError("The popup WebView is not attached to its host.")
        }
        self.webview = webview
        self.originalParent = parent
        self.originalFrame = webview.frame
        self.originalAutoresizingMask = webview.autoresizingMask
        self.dismiss = dismiss
        super.init()
        // Tauri resolves native handles through contentView.window. Keep its parent
        // view installed and move only the WKWebView into an independent container.
        let controller = NSViewController()
        controller.view = content
        popover.contentViewController = controller
        popover.contentSize = NSSize(width: 370, height: 530)
        popover.behavior = .transient
        popover.animates = false
        popover.delegate = self
        let identity = ObjectIdentifier(window)
        closing = NotificationCenter.default.addObserver(forName: NSWindow.willCloseNotification,
                                                         object: window, queue: nil) { [weak self] _ in
            self?.dispose()
            trayPopovers.removeValue(forKey: identity)
        }
    }

    func show(from status: NSStatusItem) throws {
        guard !disposed, let parent = originalParent, parent.window != nil else {
            throw popupError("The popup host is no longer available.")
        }
        guard let button = status.button, button.window != nil else {
            throw popupError("The menu-bar button is not attached to a window.")
        }
        close(notify: false)
        generation += 1
        originalFrame = webview.frame
        originalAutoresizingMask = webview.autoresizingMask
        content.addSubview(webview)
        webview.frame = content.bounds
        webview.autoresizingMask = [.width, .height]
        notifyOnClose = true
        popover.show(relativeTo: button.bounds, of: button, preferredEdge: .minY)
        guard popover.isShown else {
            restoreWebview()
            throw popupError("macOS did not show the menu-bar popover.")
        }
        content.window?.makeFirstResponder(webview)
    }

    private static func findWebview(_ view: NSView) -> WKWebView? {
        if let webview = view as? WKWebView { return webview }
        for child in view.subviews {
            if let webview = findWebview(child) { return webview }
        }
        return nil
    }

    func close(notify: Bool) {
        guard popover.isShown else {
            restoreWebview()
            return
        }
        notifyOnClose = notify
        popover.close()
    }

    func popoverDidClose(_ notification: Notification) {
        let notify = notifyOnClose
        notifyOnClose = true
        restoreWebview()
        if notify && !disposed {
            let closedGeneration = generation
            // Destroying the Tauri window inside AppKit's close callback is reentrant.
            DispatchQueue.main.async { [weak self] in
                guard let self = self, !self.disposed, self.generation == closedGeneration,
                      !self.popover.isShown else { return }
                self.dismiss(0)
            }
        }
    }

    func popoverShouldDetach(_ popover: NSPopover) -> Bool { false }

    func dispose() {
        guard !disposed else { return }
        disposed = true
        generation += 1
        close(notify: false)
        popover.delegate = nil
        popover.contentViewController = nil
        if let closing = closing { NotificationCenter.default.removeObserver(closing) }
        closing = nil
    }

    private func restoreWebview() {
        guard webview.superview === content else { return }
        if let parent = originalParent {
            parent.addSubview(webview)
            webview.frame = originalFrame
            webview.autoresizingMask = originalAutoresizingMask
        } else {
            webview.removeFromSuperview()
        }
    }

    deinit {
        if let closing = closing { NotificationCenter.default.removeObserver(closing) }
    }
}

private func popupError(_ message: String) -> NSError {
    NSError(domain: "cloudreve.desktop.popup", code: 1, userInfo: [NSLocalizedDescriptionKey: message])
}

private func popupObject<T: AnyObject>(_ request: [String: Any], _ key: String, as type: T.Type) throws -> T {
    guard Thread.isMainThread,
          let address = request[key] as? NSNumber,
          let pointer = UnsafeMutableRawPointer(bitPattern: address.uintValue) else {
        throw popupError("Popup operations require a native handle on the main thread.")
    }
    // These handles come only from Tauri's native window/tray APIs, never frontend input.
    return Unmanaged<T>.fromOpaque(pointer).takeUnretainedValue()
}

private func configurePopup(_ request: [String: Any]) throws {
    let window: NSWindow = try popupObject(request, "window", as: NSWindow.self)
    let identity = ObjectIdentifier(window)
    if trayPopovers[identity] == nil {
        guard let address = request["dismiss_callback"] as? NSNumber, address.uintValue != 0 else {
            throw popupError("The popup dismissal callback is unavailable.")
        }
        let dismiss = unsafeBitCast(address.uintValue, to: (@convention(c) (UInt32) -> Void).self)
        trayPopovers[identity] = try TrayPopover(window: window, dismiss: dismiss)
    }
}

private func providerUnavailable(_ message: String) -> NSError {
    NSError(domain: NSCocoaErrorDomain, code: NSFileReadNoPermissionError,
            userInfo: [NSLocalizedDescriptionKey: message])
}

private func signingInformation(_ url: URL) throws -> [String: Any] {
    var code: SecStaticCode?
    let status = SecStaticCodeCreateWithPath(url as CFURL, [], &code)
    guard status == errSecSuccess, let code = code else {
        throw providerUnavailable("Cannot inspect the signature of \(url.lastPathComponent) (OSStatus \(status)). Install the complete signed Cloudreve.app.")
    }
    let validity = SecStaticCodeCheckValidity(code, [], nil)
    guard validity == errSecSuccess else {
        throw providerUnavailable("The signature of \(url.lastPathComponent) is invalid (OSStatus \(validity)). Rebuild and sign the complete app and extension.")
    }
    var information: CFDictionary?
    let infoStatus = SecCodeCopySigningInformation(code, SecCSFlags(rawValue: kSecCSSigningInformation), &information)
    guard infoStatus == errSecSuccess, let information = information as? [String: Any] else {
        throw providerUnavailable("Cannot read the app's signing information (OSStatus \(infoStatus)).")
    }
    return information
}

private func authorizedAppGroup() throws -> String {
    let host = try signingInformation(Bundle.main.bundleURL)
    guard let team = host[kSecCodeInfoTeamIdentifier as String] as? String, !team.isEmpty else {
        throw providerUnavailable("File Provider is unavailable in this ad-hoc/unsigned build. Sign Cloudreve.app and its extension with an Apple developer identity and authorize the shared App Group. This build can be used to preview the UI; no shared file data was accessed.")
    }
    guard let group = Bundle.main.object(forInfoDictionaryKey: "CloudreveAppGroup") as? String,
          let entitlements = host[kSecCodeInfoEntitlementsDict as String] as? [String: Any],
          let groups = entitlements["com.apple.security.application-groups"] as? [String],
          groups.contains(group) else {
        throw providerUnavailable("Cloudreve's App Group configuration does not match its signed entitlements.")
    }
    let extensionURL = Bundle.main.bundleURL.appendingPathComponent("Contents/PlugIns/CloudreveFileProvider.appex")
    if !group.hasPrefix(team + ".") {
        guard group.hasPrefix("group."),
              FileManager.default.fileExists(atPath: Bundle.main.bundleURL.appendingPathComponent("Contents/embedded.provisionprofile").path),
              FileManager.default.fileExists(atPath: extensionURL.appendingPathComponent("Contents/embedded.provisionprofile").path) else {
            throw providerUnavailable("Use a macOS App Group prefixed by your developer Team ID, or embed matching provisioning profiles for the registered group. Cloudreve will not request access to an unauthorized group container.")
        }
    }
    let extensionInfo = try signingInformation(extensionURL)
    guard extensionInfo[kSecCodeInfoTeamIdentifier as String] as? String == team,
          let extensionEntitlements = extensionInfo[kSecCodeInfoEntitlementsDict as String] as? [String: Any],
          let extensionGroups = extensionEntitlements["com.apple.security.application-groups"] as? [String],
          extensionGroups.contains(group),
          Bundle(url: extensionURL)?.object(forInfoDictionaryKey: "CloudreveAppGroup") as? String == group else {
        throw providerUnavailable("Cloudreve and its File Provider extension must be signed by the same team and share the same authorized App Group.")
    }
    return group
}

private func waitFor<T>(_ start: (@escaping (Result<T, Error>) -> Void) -> Void) throws -> T {
    precondition(!Thread.isMainThread, "File Provider host calls must run off the main thread")
    let semaphore = DispatchSemaphore(value: 0)
    var result: Result<T, Error>?
    start { value in
        result = value
        semaphore.signal()
    }
    guard semaphore.wait(timeout: .now() + 30) == .success else {
        throw NSError(domain: NSCocoaErrorDomain, code: NSXPCConnectionReplyInvalid,
                      userInfo: [NSLocalizedDescriptionKey: "macOS did not respond to the File Provider request within 30 seconds. Check the extension's signing and enabled status in System Settings."])
    }
    return try result!.get()
}

private func registeredDomains() throws -> [NSFileProviderDomain] {
    try waitFor { done in
        NSFileProviderManager.getDomainsWithCompletionHandler { domains, error in
            if let error = error { done(.failure(error)) } else { done(.success(domains)) }
        }
    }
}

private func domainStatus(_ domain: NSFileProviderDomain) -> String {
    if !domain.userEnabled { return "needs_enablement" }
    return domain.isDisconnected ? "disconnected" : "ready"
}

private func enabledDomain(_ id: String) throws -> NSFileProviderDomain {
    guard let domain = try registeredDomains().first(where: { $0.identifier.rawValue == id }) else {
        throw NSFileProviderError(.providerNotFound)
    }
    guard domain.userEnabled, !domain.isDisconnected else {
        throw providerUnavailable("macOS has disabled Cloudreve synchronization for this drive. Enable Cloudreve under File Providers in System Settings and check that the app and extension have valid signing and App Group authorization.")
    }
    return domain
}

private func domainManager(_ id: String) throws -> NSFileProviderManager {
    let domain = NSFileProviderDomain(identifier: NSFileProviderDomainIdentifier(id), displayName: "Cloudreve")
    guard let manager = NSFileProviderManager(for: domain) else {
        throw NSError(domain: NSFileProviderErrorDomain, code: NSFileProviderError.providerNotFound.rawValue)
    }
    return manager
}

private func visibleURL(_ id: String) throws -> URL {
    let domain = try enabledDomain(id)
    guard let manager = NSFileProviderManager(for: domain) else { throw NSFileProviderError(.providerNotFound) }
    return try waitFor { done in
        manager.getUserVisibleURL(for: .rootContainer) { url, error in
            if let error = error { done(.failure(error)) }
            else if let url = url { done(.success(url)) }
            else { done(.failure(CocoaError(.fileNoSuchFile))) }
        }
    }
}

private func perform(_ request: [String: Any]) throws -> Any {
    switch request["kind"] as? String {
    case "notification_status":
        return try waitFor { done in
            UNUserNotificationCenter.current().getNotificationSettings { settings in
                switch settings.authorizationStatus {
                case .notDetermined: done(.success("not_determined"))
                case .denied: done(.success("denied"))
                case .authorized, .provisional: done(.success("authorized"))
                @unknown default: done(.failure(CocoaError(.featureUnsupported)))
                }
            }
        } as String
    case "notification_settings":
        guard let identifier = Bundle.main.bundleIdentifier else { throw CocoaError(.coderValueNotFound) }
        var url = URLComponents(string: "x-apple.systempreferences:com.apple.preference.notifications")!
        url.queryItems = [URLQueryItem(name: "id", value: identifier)]
        guard let destination = url.url else { throw CocoaError(.fileReadUnsupportedScheme) }
        let opened: Bool = try waitFor { done in
            DispatchQueue.main.async { done(.success(NSWorkspace.shared.open(destination))) }
        }
        guard opened else { throw CocoaError(.fileReadUnknown) }
        return true
    case "file_type_icon":
        guard let name = request["name"] as? String, let size = request["size"] as? Int,
              (1...256).contains(size) else { throw CocoaError(.coderInvalidValue) }
        return try waitFor { done in
            DispatchQueue.main.async {
                let type = UTType(filenameExtension: (name as NSString).pathExtension) ?? .data
                let icon = NSWorkspace.shared.icon(for: type)
                guard let bitmap = NSBitmapImageRep(bitmapDataPlanes: nil, pixelsWide: size, pixelsHigh: size,
                    bitsPerSample: 8, samplesPerPixel: 4, hasAlpha: true, isPlanar: false,
                    colorSpaceName: .deviceRGB, bytesPerRow: size * 4, bitsPerPixel: 32),
                    let context = NSGraphicsContext(bitmapImageRep: bitmap) else {
                    done(.failure(CocoaError(.fileReadUnknown))); return
                }
                NSGraphicsContext.saveGraphicsState()
                NSGraphicsContext.current = context
                context.cgContext.clear(CGRect(x: 0, y: 0, width: size, height: size))
                icon.draw(in: NSRect(x: 0, y: 0, width: size, height: size))
                NSGraphicsContext.restoreGraphicsState()
                guard let data = bitmap.representation(using: .png, properties: [:]) else {
                    done(.failure(CocoaError(.fileReadUnknown))); return
                }
                done(.success(data.base64EncodedString()))
            }
        } as String
    case "notification_permission":
        return try waitFor { done in
            UNUserNotificationCenter.current().delegate = ConflictNotifications.shared
            UNUserNotificationCenter.current().requestAuthorization(options: [.alert, .sound]) { granted, error in
                if let error = error { done(.failure(error)) } else { done(.success(granted)) }
            }
        } as Bool
    case "notify_conflict":
        guard let key = request["key"] as? String, let name = request["name"] as? String else { throw CocoaError(.coderValueNotFound) }
        let chinese = (request["language"] as? String ?? Locale.preferredLanguages.first ?? "en").hasPrefix("zh")
        return try waitFor { done in
            let center = UNUserNotificationCenter.current()
            center.delegate = ConflictNotifications.shared
            func send() {
                let content = UNMutableNotificationContent()
                content.title = chinese ? "Cloudreve 同步冲突" : "Cloudreve sync conflict"
                content.body = chinese ? "\(name)：本地版本已保留，点击选择处理方式。" : "\(name): Your local version is preserved. Click to resolve."
                content.threadIdentifier = "cloudreve-conflicts"
                center.add(UNNotificationRequest(identifier: key, content: content, trigger: nil)) { error in
                    if let error = error { done(.failure(error)) } else { done(.success(true)) }
                }
            }
            center.getNotificationSettings { settings in
                if settings.authorizationStatus == .notDetermined {
                    center.requestAuthorization(options: [.alert, .sound]) { granted, error in
                        if let error = error { done(.failure(error)) }
                        else if granted { send() }
                        else { done(.success(false)) }
                    }
                } else if settings.authorizationStatus == .authorized || settings.authorizationStatus == .provisional {
                    send()
                } else { done(.success(false)) }
            }
        } as Bool
    case "retry_conflict":
        guard let id = request["id"] as? String, let item = request["item"] as? String else { throw CocoaError(.coderValueNotFound) }
        let manager = try domainManager(id)
        let _: Bool = try waitFor { done in
            manager.requestModification(of: [.contents], forItemWithIdentifier: NSFileProviderItemIdentifier(item), options: []) { error in
                if let error = error { done(.failure(error)); return }
                manager.signalErrorResolved(NSFileProviderError(.cannotSynchronize)) { error in
                    if let error = error { done(.failure(error)) } else { done(.success(true)) }
                }
            }
        }
        return true
    case "retry_network", "retry_excluded":
        guard let id = request["id"] as? String else { throw CocoaError(.coderValueNotFound) }
        let manager = try domainManager(id)
        return try waitFor { done in
            let code: NSFileProviderError.Code = request["kind"] as? String == "retry_excluded" ? .excludedFromSync : .serverUnreachable
            manager.signalErrorResolved(NSFileProviderError(code)) { error in
                if let error = error { done(.failure(error)) } else { done(.success(true)) }
            }
        } as Bool
    case "reveal_item":
        guard let id = request["id"] as? String, let item = request["item"] as? String else { throw CocoaError(.coderValueNotFound) }
        let manager = try domainManager(id)
        let url: URL = try waitFor { done in
            manager.getUserVisibleURL(for: item == "root" ? .rootContainer : NSFileProviderItemIdentifier(item)) { url, error in
                if let error = error { done(.failure(error)) }
                else if let url = url { done(.success(url)) }
                else { done(.failure(CocoaError(.fileNoSuchFile))) }
            }
        }
        return try waitFor { done in
            DispatchQueue.main.async {
                NSWorkspace.shared.activateFileViewerSelecting([url])
                done(.success(true))
            }
        } as Bool
    case "popup_configure":
        try configurePopup(request)
        return true
    case "popup_present":
        let window: NSWindow = try popupObject(request, "window", as: NSWindow.self)
        let status: NSStatusItem = try popupObject(request, "tray", as: NSStatusItem.self)
        guard let controller = trayPopovers[ObjectIdentifier(window)] else { throw popupError("The popover is not configured.") }
        try controller.show(from: status)
        return true
    case "popup_close":
        let window: NSWindow = try popupObject(request, "window", as: NSWindow.self)
        trayPopovers[ObjectIdentifier(window)]?.close(notify: false)
        return true
    case "popup_visible_here":
        let window: NSWindow = try popupObject(request, "window", as: NSWindow.self)
        let popover = trayPopovers[ObjectIdentifier(window)]?.popover
        return popover?.isShown == true && popover?.contentViewController?.view.window?.isOnActiveSpace == true
    case "popup_state":
        let window: NSWindow = try popupObject(request, "window", as: NSWindow.self)
        let popover = trayPopovers[ObjectIdentifier(window)]?.popover
        let presented = popover?.contentViewController?.view.window
        return [
            "frame": presented.map { NSStringFromRect($0.frame) } ?? "none",
            "screen": presented?.screen.map { NSStringFromRect($0.frame) } ?? "none",
            "visible": popover?.isShown == true, "active_space": presented?.isOnActiveSpace == true,
            "key": presented?.isKeyWindow == true, "app_active": NSApplication.shared.isActive,
            "collection_behavior": presented?.collectionBehavior.rawValue as Any? ?? NSNull(),
            "level": presented?.level.rawValue as Any? ?? NSNull(),
        ] as [String: Any]
    case "log":
        guard let message = request["message"] as? String else { throw CocoaError(.coderValueNotFound) }
        Logger(subsystem: "cloudreve.desktop.fileprovider", category: "events")
            .error("\(message, privacy: .private)")
        return true
    case "storage":
        // Validate before touching protected containers; ad-hoc signatures cannot
        // establish persistent ownership and otherwise trigger repeated TCC prompts.
        let group = try authorizedAppGroup()
        UNUserNotificationCenter.current().delegate = ConflictNotifications.shared
        guard let container = FileManager.default.containerURL(forSecurityApplicationGroupIdentifier: group) else {
            throw NSError(domain: NSCocoaErrorDomain, code: NSFileReadNoPermissionError,
                          userInfo: [NSLocalizedDescriptionKey: "Install the signed Cloudreve.app with its File Provider extension and a matching App Group. Plain cargo tauri dev cannot register a provider."])
        }
        return container.appendingPathComponent("Cloudreve", isDirectory: true).path
    case "add":
        guard let id = request["id"] as? String, let name = request["name"] as? String else {
            throw CocoaError(.coderValueNotFound)
        }
        let domains = try registeredDomains()
        if !domains.contains(where: { $0.identifier.rawValue == id }) {
            let domain = NSFileProviderDomain(identifier: NSFileProviderDomainIdentifier(id), displayName: name)
            let _: Bool = try waitFor { done in
                NSFileProviderManager.add(domain) { error in
                    if let error = error { done(.failure(error)) } else { done(.success(true)) }
                }
            }
        }
        guard let domain = try registeredDomains().first(where: { $0.identifier.rawValue == id }) else {
            throw NSFileProviderError(.providerNotFound)
        }
        return domainStatus(domain)
    case "domain_status":
        return Dictionary(uniqueKeysWithValues: try registeredDomains().map {
            ($0.identifier.rawValue, domainStatus($0))
        })
    case "provider_settings":
        let opened: Bool = try waitFor { done in
            DispatchQueue.main.async {
                if #available(macOS 15, *) {
                    SMAppService.openSystemSettingsLoginItems()
                    done(.success(true))
                } else {
                    let url = URL(string: "x-apple.systempreferences:com.apple.ExtensionsPreferences")!
                    done(.success(NSWorkspace.shared.open(url)))
                }
            }
        }
        guard opened else { throw CocoaError(.fileReadUnknown) }
        return true
    case "remove":
        guard let id = request["id"] as? String else { throw CocoaError(.coderValueNotFound) }
        let domain = NSFileProviderDomain(identifier: NSFileProviderDomainIdentifier(id), displayName: "Cloudreve")
        let location: String = try waitFor { done in
            NSFileProviderManager.remove(domain, mode: .preserveDownloadedUserData) { url, error in
                if let error = error { done(.failure(error)) } else { done(.success(url?.path ?? "")) }
            }
        }
        return location
    case "path":
        guard let id = request["id"] as? String else { throw CocoaError(.coderValueNotFound) }
        return try visibleURL(id).path
    case "open":
        guard let id = request["id"] as? String else { throw CocoaError(.coderValueNotFound) }
        let url = try visibleURL(id)
        let opened: Bool = try waitFor { done in
            DispatchQueue.main.async { done(.success(NSWorkspace.shared.open(url))) }
        }
        guard opened else { throw CocoaError(.fileReadUnknown) }
        return true
    case "signal":
        guard let id = request["id"] as? String else { throw CocoaError(.coderValueNotFound) }
        let manager = try domainManager(id)
        let _: Bool = try waitFor { done in
            manager.signalEnumerator(for: .workingSet) { error in
                if let error = error { done(.failure(error)) } else { done(.success(true)) }
            }
        }
        return true
    case "reauthorized":
        guard let id = request["id"] as? String else { throw CocoaError(.coderValueNotFound) }
        let manager = try domainManager(id)
        let _: Bool = try waitFor { done in
            manager.signalErrorResolved(NSFileProviderError(.notAuthenticated)) { error in
                if let error = error { done(.failure(error)) } else { done(.success(true)) }
            }
        }
        return true
    case "auto_start":
        if let enabled = request["enabled"] as? Bool {
            if enabled { try SMAppService.mainApp.register() }
            else { try SMAppService.mainApp.unregister() }
        }
        return SMAppService.mainApp.status == .enabled
    default:
        throw CocoaError(.featureUnsupported)
    }
}

@_cdecl("crfp_host_call")
public func hostCall(_ input: UnsafePointer<CChar>) -> UnsafeMutablePointer<CChar>? {
    let response: [String: Any]
    do {
        let data = Data(String(cString: input).utf8)
        guard let request = try JSONSerialization.jsonObject(with: data) as? [String: Any] else {
            throw CocoaError(.coderReadCorrupt)
        }
        response = ["value": try perform(request)]
    } catch {
        response = ["error": error.localizedDescription]
    }
    do {
        let data = try JSONSerialization.data(withJSONObject: response)
        return strdup(String(decoding: data, as: UTF8.self))
    } catch {
        return strdup("{\"error\":\"Cannot encode native bridge response\"}")
    }
}

@_cdecl("crfp_host_free")
public func hostFree(_ value: UnsafeMutablePointer<CChar>?) { free(value) }
