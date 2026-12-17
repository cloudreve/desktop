import FileProvider
import Foundation
import OSLog

struct BackendFailure: Decodable {
    let code: String
    let message: String
    let item: RemoteItem?

    var error: NSError {
        if code == "collision", let item = item {
            return NSError.fileProviderErrorForCollision(with: ProviderItem(item))
        }
        if code == "deletion_rejected", let item = item {
            return NSError.fileProviderErrorForRejectedDeletion(of: ProviderItem(item))
        }
        let providerCode: NSFileProviderError.Code
        switch code {
        case "not_authenticated": providerCode = .notAuthenticated
        case "no_such_item": providerCode = .noSuchItem
        case "anchor_expired": providerCode = .syncAnchorExpired
        case "server_unreachable": providerCode = .serverUnreachable
        case "directory_not_empty": providerCode = .directoryNotEmpty
        case "conflict", "metadata_changed", "unsupported", "rollback_failed": providerCode = .cannotSynchronize
        case "excluded": providerCode = .excludedFromSync
        case "permission":
            return NSError(domain: NSCocoaErrorDomain, code: NSFileWriteNoPermissionError,
                           userInfo: [NSLocalizedDescriptionKey: message])
        case "cancelled":
            return NSError(domain: NSCocoaErrorDomain, code: NSUserCancelledError)
        case "version_unavailable":
            if #available(macOS 13.3, *) { providerCode = .versionNoLongerAvailable }
            else { return NSError(domain: NSCocoaErrorDomain, code: NSFileReadUnknownError) }
        default:
            return NSError(domain: NSCocoaErrorDomain, code: NSXPCConnectionReplyInvalid,
                           userInfo: [NSLocalizedDescriptionKey: message])
        }
        return NSError(domain: NSFileProviderErrorDomain, code: providerCode.rawValue,
                       userInfo: [NSLocalizedDescriptionKey: message])
    }
}

private struct Envelope<T: Decodable>: Decodable {
    let value: T?
    let error: BackendFailure?
}

struct EmptyResult: Decodable {}
struct DeleteResult: Decodable { let ignoreChanged: Bool? }
struct WebURLResult: Decodable { let url: String }
struct ManualSyncResult: Decodable { let retryIds: [String]; let domainWide: Bool }
struct AnchorResult: Decodable { let anchor: String }
struct EnumerationResult: Decodable { let items: [RemoteItem]; let anchor: String }
struct ChangeResult: Decodable {
    let items: [RemoteItem]
    let deleted: [String]
    let anchor: String
    let moreComing: Bool
}

final class Backend {
    private let domain: String
    private let queue = DispatchQueue(label: "org.cloudreve.file-provider.backend", qos: .utility)
    private let downloads = DispatchQueue(label: "org.cloudreve.file-provider.downloads", qos: .utility, attributes: .concurrent)
    private let previews: OperationQueue = {
        let queue = OperationQueue()
        queue.maxConcurrentOperationCount = 4
        queue.qualityOfService = .userInitiated
        return queue
    }()
    private let lock = NSLock()
    private var running: [String: Progress] = [:]
    private var uploadingItems: [String: String] = [:]
    private var invalidated = false
    private var watcher: String?
    private var localRoot: URL?
    private let localRootLock = NSLock()
    private let logger = Logger(subsystem: "cloudreve.desktop.fileprovider", category: "backend")

    init(domain: NSFileProviderDomain) {
        self.domain = domain.identifier.rawValue
        queue.async { self.startWatching() }
    }

    private func storagePath() throws -> String {
        guard let group = Bundle.main.object(forInfoDictionaryKey: "CloudreveAppGroup") as? String,
              let container = FileManager.default.containerURL(forSecurityApplicationGroupIdentifier: group) else {
            throw CocoaError(.fileReadNoPermission)
        }
        return container.appendingPathComponent("Cloudreve").path
    }

    private func localRootPath() -> String? {
        localRootLock.lock()
        defer { localRootLock.unlock() }
        if let root = localRoot { return root.path }
        guard let manager = NSFileProviderManager(for: NSFileProviderDomain(
            identifier: NSFileProviderDomainIdentifier(domain), displayName: "Cloudreve")) else { return nil }
        let done = DispatchSemaphore(value: 0)
        var result: URL?
        manager.getUserVisibleURL(for: .rootContainer) { url, error in
            if let error = error {
                self.logger.error("Cannot locate the drive's folder: \(error.localizedDescription, privacy: .private)")
            }
            result = url
            done.signal()
        }
        guard done.wait(timeout: .now() + 10) == .success, let url = result else { return nil }
        // Access lasts as long as this process
        _ = url.startAccessingSecurityScopedResource()
        localRoot = url
        return url.path
    }

    private func startWatching() {
        do {
            let data = try JSONSerialization.data(withJSONObject: [
                "storage_path": try storagePath(), "domain_id": domain,
            ])
            guard let response = crfp_watch_start(String(decoding: data, as: UTF8.self)) else {
                throw CocoaError(.xpcConnectionReplyInvalid)
            }
            defer { crfp_free(response) }
            let envelope = try JSONDecoder().decode(Envelope<String>.self, from: Data(String(cString: response).utf8))
            if let error = envelope.error { throw error.error }
            guard let id = envelope.value else { throw CocoaError(.coderReadCorrupt) }
            lock.lock()
            if invalidated {
                lock.unlock()
                crfp_watch_stop(id)
            } else {
                watcher = id
                lock.unlock()
            }
        } catch {
            logger.error("Cannot start change notifications: \(error.localizedDescription, privacy: .private)")
        }
    }

    @discardableResult
    func perform<T: Decodable>(_ operation: [String: Any],
                               completion: @escaping (Result<T, Error>) -> Void) -> Progress {
        let id = UUID().uuidString
        let progress = Progress(totalUnitCount: 1)
        progress.isCancellable = true
        lock.lock()
        guard !invalidated, crfp_begin(id) else {
            lock.unlock()
            completion(.failure(CocoaError(.userCancelled)))
            return progress
        }
        running[id] = progress
        if operation["contents"] != nil {
            uploadingItems[id] = (operation["id"] ?? operation["request_id"]) as? String
        }
        lock.unlock()
        progress.cancellationHandler = { crfp_cancel(id) }
        if progress.isCancelled { crfp_cancel(id) }
        let work = {
            defer { crfp_end(id) }
            let timer = DispatchSource.makeTimerSource(queue: .global(qos: .utility))
            timer.schedule(deadline: .now(), repeating: .milliseconds(200))
            timer.setEventHandler {
                var total: UInt64 = 0
                let completed = crfp_progress(id, &total)
                if total > 0 {
                    progress.totalUnitCount = Int64(clamping: total)
                    progress.completedUnitCount = Int64(clamping: completed)
                }
            }
            timer.resume()
            let result: Result<T, Error>
            do {
                var request: [String: Any] = [
                    "request_id": id, "storage_path": try self.storagePath(),
                    "domain_id": self.domain, "operation": operation,
                ]
                if ["create", "modify", "delete", "ignored_items"].contains(operation["kind"] as? String) {
                    // Without it, ignored files would be uploaded. macOS tries again later.
                    guard let root = self.localRootPath() else { throw NSFileProviderError(.serverUnreachable) }
                    request["local_root"] = root
                } else if operation["kind"] as? String == "fetch" {
                    request["local_root"] = self.localRootPath()
                }
                let data = try JSONSerialization.data(withJSONObject: request)
                guard let response = crfp_call(String(decoding: data, as: UTF8.self)) else {
                    throw CocoaError(.xpcConnectionReplyInvalid)
                }
                defer { crfp_free(response) }
                let decoder = JSONDecoder()
                decoder.keyDecodingStrategy = .convertFromSnakeCase
                let envelope = try decoder.decode(Envelope<T>.self, from: Data(String(cString: response).utf8))
                if let error = envelope.error { throw error.error }
                guard let value = envelope.value else { throw CocoaError(.coderReadCorrupt) }
                progress.completedUnitCount = progress.totalUnitCount
                result = .success(value)
            } catch {
                self.logger.error("Provider request failed: \(error.localizedDescription, privacy: .private)")
                result = .failure(error)
            }
            timer.cancel()
            self.lock.lock()
            self.running.removeValue(forKey: id)
            self.uploadingItems.removeValue(forKey: id)
            self.lock.unlock()
            completion(result)
        }
        switch operation["kind"] as? String {
        case "thumbnail": previews.addOperation(work)
        case "fetch": downloads.async(execute: work)
        default: queue.async(execute: work)
        }
        return progress
    }

    func cancelUploads(for identifier: String) {
        lock.lock()
        let uploads = uploadingItems.filter { $0.value == identifier }.keys.compactMap { running[$0] }
        lock.unlock()
        for upload in uploads { upload.cancel() }
    }

    func invalidate() {
        lock.lock()
        invalidated = true
        let progresses = Array(running.values)
        let watcher = self.watcher
        self.watcher = nil
        lock.unlock()
        if let watcher = watcher { crfp_watch_stop(watcher) }
        for progress in progresses { progress.cancel() }
    }
}
