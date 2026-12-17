import FileProvider
import AppKit
import Foundation
import OSLog
import UniformTypeIdentifiers

final class FileProviderExtension: NSObject, NSFileProviderReplicatedExtension, NSFileProviderCustomAction,
                                   NSFileProviderThumbnailing {
    private let backend: Backend
    private let manager: NSFileProviderManager?
    private let logger = Logger(subsystem: "cloudreve.desktop.fileprovider", category: "extension")
    private let ignoreQueue = DispatchQueue(label: "org.cloudreve.file-provider.ignore", qos: .utility)
    private var ignoreCheck: DispatchWorkItem?
    private var recheckExcluded = false

    required init(domain: NSFileProviderDomain) {
        backend = Backend(domain: domain)
        manager = NSFileProviderManager(for: domain)
        super.init()
        // Finishes what a previous run of this process was still excluding
        applyIgnoreFiles(recheck: false, after: 5)
    }

    func invalidate() {
        ignoreQueue.async { self.ignoreCheck?.cancel() }
        backend.invalidate()
    }

    func performAction(identifier actionIdentifier: NSFileProviderExtensionActionIdentifier,
                       onItemsWithIdentifiers itemIdentifiers: [NSFileProviderItemIdentifier],
                       completionHandler: @escaping (Error?) -> Void) -> Progress {
        let progress = Progress(totalUnitCount: 2)
        let lock = NSLock()
        var completed = false
        func finish(_ error: Error?) {
            lock.lock()
            guard !completed else { lock.unlock(); return }
            completed = true
            lock.unlock()
            progress.cancellationHandler = nil
            progress.completedUnitCount = 1
            completionHandler(error)
        }
        progress.cancellationHandler = { finish(CocoaError(.userCancelled)) }
        let viewOnline = actionIdentifier.rawValue == "cloudreve.view-online"
        let syncAction = ManualSyncAction(rawValue: actionIdentifier.rawValue)
        let resolveConflict = actionIdentifier.rawValue == "cloudreve.resolve-conflict"
        guard ((viewOnline || resolveConflict) && itemIdentifiers.count == 1) || syncAction != nil else {
            finish(CocoaError(.featureUnsupported))
            return progress
        }
        if resolveConflict {
            let request = backend.perform([
                "kind": "conflict_status", "id": backendIdentifier(itemIdentifiers[0]),
            ]) { (result: Result<EmptyResult, Error>) in
                switch result {
                case .success:
                    DispatchQueue.main.async {
                        guard !progress.isCancelled else { finish(CocoaError(.userCancelled)); return }
                        finish(NSWorkspace.shared.open(URL(string: "cloudreve://conflicts")!) ? nil : CocoaError(.fileReadUnknown))
                    }
                case .failure(let error): finish(error)
                }
            }
            progress.addChild(request, withPendingUnitCount: 1)
            if progress.isCancelled { request.cancel() }
            return progress
        }
        if let action = syncAction {
            guard let manager = manager else {
                finish(NSFileProviderError(.providerNotFound))
                return progress
            }
            let operation: [String: Any]
            do { operation = try action.operation(for: itemIdentifiers) }
            catch { finish(error); return progress }
            let request = backend.perform(operation) { (result: Result<ManualSyncResult, Error>) in
                switch result {
                case .success(let value):
                    guard !progress.isCancelled else { finish(CocoaError(.userCancelled)); return }
                    manager.signalEnumerator(for: .workingSet) { error in
                        if let error = error { finish(error); return }
                        guard !progress.isCancelled else { finish(CocoaError(.userCancelled)); return }
                        if value.domainWide {
                            self.applyIgnoreFiles()
                            manager.signalErrorResolved(NSFileProviderError(.serverUnreachable)) { finish($0) }
                        } else {
                            self.scheduleRetries(value.retryIds, manager: manager, progress: progress, completion: finish)
                        }
                    }
                case .failure(let error): finish(error)
                }
            }
            progress.addChild(request, withPendingUnitCount: 1)
            if progress.isCancelled { request.cancel() }
            return progress
        }
        let request = backend.perform([
            "kind": "web_url", "id": backendIdentifier(itemIdentifiers[0]),
        ]) { (result: Result<WebURLResult, Error>) in
            switch result {
            case .success(let value):
                DispatchQueue.main.async {
                    guard !progress.isCancelled else { finish(CocoaError(.userCancelled)); return }
                    guard let url = URL(string: value.url),
                          let scheme = url.scheme?.lowercased(),
                          ["https", "http"].contains(scheme),
                          url.host != nil, url.user == nil, url.password == nil else {
                        finish(CocoaError(.fileReadUnsupportedScheme))
                        return
                    }
                    guard NSWorkspace.shared.open(url) else {
                        finish(CocoaError(.fileReadUnknown))
                        return
                    }
                    finish(nil)
                }
            case .failure(let error): finish(error)
            }
        }
        progress.addChild(request, withPendingUnitCount: 1)
        if progress.isCancelled { request.cancel() }
        return progress
    }

    /// Asks macOS to hand us what an ignore file now excludes, and to offer again what is excluded.
    /// shortcut: macOS does not report edits inside an excluded folder, so a rule typed into a blank
    /// ignore file counts after the next sync. Watch those files from the app if that is too slow.
    /// No `recheck` for an ignore file that is itself excluded: it would be offered again, forever.
    private func applyIgnoreFiles(recheck: Bool = true, after delay: TimeInterval = 0) {
        ignoreQueue.async {
            self.recheckExcluded = self.recheckExcluded || recheck
            self.scheduleIgnoreCheck(after: delay, nextDelay: 2)
        }
    }

    private func scheduleIgnoreCheck(after delay: TimeInterval, nextDelay: TimeInterval) {
        ignoreCheck?.cancel()
        let check = DispatchWorkItem { self.excludeIgnoredItems(nextDelay: nextDelay) }
        ignoreCheck = check
        ignoreQueue.asyncAfter(deadline: .now() + delay, execute: check)
    }

    private func excludeIgnoredItems(nextDelay: TimeInterval) {
        let current = ignoreCheck
        backend.perform(["kind": "ignored_items"]) { [weak self] (result: Result<ManualSyncResult, Error>) in
            guard let self = self, case .success(let value) = result, let manager = self.manager else { return }
            // macOS forgets the items that it is still excluding when it is told to offer them
            // again, so wait until all of them left the cloud. After 8 minutes something else is wrong.
            if !value.retryIds.isEmpty && nextDelay < 300 {
                self.scheduleRetries(value.retryIds, of: .contentModificationDate, manager: manager, progress: Progress()) { error in
                    if let error = error {
                        self.logger.error("Cannot apply ignore files: \(error.localizedDescription, privacy: .private)")
                    }
                    self.ignoreQueue.async {
                        // A newer check must not wait for the retry of this one
                        guard self.ignoreCheck === current else { return }
                        self.scheduleIgnoreCheck(after: nextDelay, nextDelay: nextDelay * 2)
                    }
                }
                return
            }
            self.ignoreQueue.async {
                guard self.recheckExcluded, self.ignoreCheck === current else { return }
                self.recheckExcluded = false
                manager.signalErrorResolved(NSFileProviderError(.excludedFromSync)) { error in
                    if let error = error {
                        self.logger.error("Cannot re-check excluded items: \(error.localizedDescription, privacy: .private)")
                    }
                }
            }
        }
    }

    /// macOS can take minutes to download a new ignore file by itself.
    private func downloadIgnoreFiles(_ items: [RemoteItem]) {
        let files = items.filter { !$0.folder && isIgnoreFile($0.name) }
        guard !files.isEmpty else { return }
        // shortcut: macOS does not say when the file is in place, so wait a little.
        DispatchQueue.global(qos: .utility).asyncAfter(deadline: .now() + 2) {
            for file in files { self.requestDownload(of: providerIdentifier(file.id)) }
        }
    }

    private func requestDownload(of item: NSFileProviderItemIdentifier) {
        manager?.requestDownloadForItem(withIdentifier: item, requestedRange: NSRange(location: NSNotFound, length: 0)) { error in
            if let error = error {
                self.logger.error("Cannot download an ignore file or ignored file: \(error.localizedDescription, privacy: .private)")
            }
        }
    }

    private func scheduleRetries(_ ids: [String], of fields: NSFileProviderItemFields = [], manager: NSFileProviderManager,
                                 progress: Progress, completion: @escaping (Error?) -> Void) {
        func next(_ index: Int) {
            guard !progress.isCancelled else { completion(CocoaError(.userCancelled)); return }
            guard index < ids.count else { completion(nil); return }
            // Empty fields preserve native dirty fields without forcing a clean
            // file's contents to upload or a dataless file to download.
            manager.requestModification(of: fields, forItemWithIdentifier: providerIdentifier(ids[index]), options: []) { error in
                if let error = error {
                    let value = error as NSError
                    guard value.domain == NSFileProviderErrorDomain && value.code == NSFileProviderError.noSuchItem.rawValue else {
                        completion(error); return
                    }
                    self.logger.debug("Item disappeared before its scoped retry could be scheduled")
                }
                DispatchQueue.global(qos: .utility).async { next(index + 1) }
            }
        }
        next(0)
    }

    private func signalChanges() {
        manager?.signalEnumerator(for: .workingSet) { [weak self] error in
            if let error = error {
                self?.logger.error("Cannot signal changes: \(error.localizedDescription, privacy: .private)")
            }
        }
    }

    func enumerator(for containerItemIdentifier: NSFileProviderItemIdentifier,
                    request: NSFileProviderRequest) throws -> NSFileProviderEnumerator {
        if containerItemIdentifier == .trashContainer { throw CocoaError(.featureUnsupported) }
        return Enumerator(backend: backend, container: containerItemIdentifier) { [weak self] in self?.downloadIgnoreFiles($0) }
    }

    func item(for identifier: NSFileProviderItemIdentifier, request: NSFileProviderRequest,
              completionHandler: @escaping (NSFileProviderItem?, Error?) -> Void) -> Progress {
        backend.perform(["kind": "item", "id": backendIdentifier(identifier)]) { (result: Result<RemoteItem, Error>) in
            switch result {
            case .success(let item): completionHandler(ProviderItem(item), nil)
            case .failure(let error): completionHandler(nil, error)
            }
        }
    }

    func fetchContents(for identifier: NSFileProviderItemIdentifier, version requestedVersion: NSFileProviderItemVersion?,
                       request: NSFileProviderRequest,
                       completionHandler: @escaping (URL?, NSFileProviderItem?, Error?) -> Void) -> Progress {
        do {
            guard let manager = manager else { throw NSFileProviderError(.providerNotFound) }
            let destination = try manager.temporaryDirectoryURL().appendingPathComponent(UUID().uuidString)
            var operation: [String: Any] = ["kind": "fetch", "id": backendIdentifier(identifier), "destination": destination.path]
            if let version = requestedVersion {
                operation["version"] = String(decoding: version.contentVersion, as: UTF8.self)
            }
            return backend.perform(operation) { (result: Result<RemoteItem, Error>) in
                switch result {
                case .success(let item):
                    completionHandler(destination, ProviderItem(item), nil)
                    if item.ignoreChanged == true {
                        // shortcut: macOS does not say when the file is in place, so wait a little.
                        self.applyIgnoreFiles(recheck: isIgnoreFile(item.name), after: 3)
                    }
                case .failure(let error): completionHandler(nil, nil, error)
                }
            }
        } catch {
            completionHandler(nil, nil, error)
            return Progress()
        }
    }

    func fetchThumbnails(for itemIdentifiers: [NSFileProviderItemIdentifier], requestedSize size: CGSize,
                         perThumbnailCompletionHandler: @escaping (NSFileProviderItemIdentifier, Data?, Error?) -> Void,
                         completionHandler: @escaping (Error?) -> Void) -> Progress {
        let progress = Progress(totalUnitCount: Int64(itemIdentifiers.count))
        let directory: URL
        do {
            guard let manager = manager else { throw NSFileProviderError(.providerNotFound) }
            directory = try manager.temporaryDirectoryURL()
        } catch {
            completionHandler(error)
            return progress
        }
        let group = DispatchGroup()
        for identifier in itemIdentifiers {
            group.enter()
            let file = directory.appendingPathComponent(UUID().uuidString)
            let request = backend.perform([
                "kind": "thumbnail", "id": backendIdentifier(identifier), "destination": file.path,
            ]) { (result: Result<EmptyResult, Error>) in
                defer { group.leave() }
                switch result {
                case .success:
                    perThumbnailCompletionHandler(identifier, try? Data(contentsOf: file), nil)
                case .failure(let error): perThumbnailCompletionHandler(identifier, nil, error)
                }
                try? FileManager.default.removeItem(at: file)
            }
            progress.addChild(request, withPendingUnitCount: 1)
        }
        group.notify(queue: .global(qos: .userInitiated)) {
            completionHandler(progress.isCancelled ? CocoaError(.userCancelled) : nil)
        }
        return progress
    }

    func createItem(basedOn itemTemplate: NSFileProviderItem, fields: NSFileProviderItemFields,
                    contents url: URL?, options: NSFileProviderCreateItemOptions, request: NSFileProviderRequest,
                    completionHandler: @escaping (NSFileProviderItem?, NSFileProviderItemFields, Bool, Error?) -> Void) -> Progress {
        if itemTemplate.contentType == .symbolicLink {
            completionHandler(nil, [], false, CocoaError(.featureUnsupported))
            return Progress()
        }
        var operation: [String: Any] = [
            "kind": "create", "request_id": itemTemplate.itemIdentifier.rawValue,
            "parent": backendIdentifier(itemTemplate.parentItemIdentifier),
            "name": itemTemplate.filename, "folder": itemTemplate.contentType?.conforms(to: .directory) == true,
        ]
        if let url = url { operation["contents"] = url.path }
        let accessingContents = url?.startAccessingSecurityScopedResource() == true
        return backend.perform(operation) { (result: Result<RemoteItem, Error>) in
            defer { if accessingContents { url?.stopAccessingSecurityScopedResource() } }
            switch result {
            case .success(let item):
                let supported: NSFileProviderItemFields = [.filename, .parentItemIdentifier, .contents]
                completionHandler(ProviderItem(item), fields.subtracting(supported), false, nil)
                self.signalChanges()
                if item.ignoreChanged == true { self.applyIgnoreFiles() }
            case .failure(let error):
                completionHandler(nil, [], false, error)
                self.signalChanges()
                // A blank ignore file excludes itself together with its folder
                if isIgnoreFile(itemTemplate.filename) { self.applyIgnoreFiles(recheck: false) }
            }
        }
    }

    func modifyItem(_ item: NSFileProviderItem, baseVersion version: NSFileProviderItemVersion,
                    changedFields: NSFileProviderItemFields, contents newContents: URL?,
                    options: NSFileProviderModifyItemOptions, request: NSFileProviderRequest,
                    completionHandler: @escaping (NSFileProviderItem?, NSFileProviderItemFields, Bool, Error?) -> Void) -> Progress {
        if changedFields.contains(.contents) && newContents == nil {
            completionHandler(nil, [], false, CocoaError(.fileReadUnknown))
            return Progress()
        }
        var operation: [String: Any] = [
            "kind": "modify", "id": backendIdentifier(item.itemIdentifier),
            "content_version": String(decoding: version.contentVersion, as: UTF8.self),
            "metadata_version": String(decoding: version.metadataVersion, as: UTF8.self),
        ]
        if changedFields.contains(.filename) { operation["name"] = item.filename }
        if changedFields.contains(.parentItemIdentifier) { operation["parent"] = backendIdentifier(item.parentItemIdentifier) }
        if changedFields.contains(.contents), let url = newContents { operation["contents"] = url.path }
        let accessingContents = newContents?.startAccessingSecurityScopedResource() == true
        return backend.perform(operation) { (result: Result<RemoteItem, Error>) in
            defer { if accessingContents { newContents?.stopAccessingSecurityScopedResource() } }
            switch result {
            case .success(let updated):
                let supported: NSFileProviderItemFields = [.filename, .parentItemIdentifier, .contents]
                completionHandler(ProviderItem(updated), changedFields.subtracting(supported), false, nil)
                self.signalChanges()
                if updated.ignoreChanged == true { self.applyIgnoreFiles() }
            case .failure(let error):
                completionHandler(nil, [], false, error)
                self.signalChanges()
                if (error as NSError).domain == NSFileProviderErrorDomain,
                   (error as NSError).code == NSFileProviderError.excludedFromSync.rawValue,
                   item.contentType?.conforms(to: .directory) != true {
                    // macOS downloads an excluded folder by itself, but not a single file
                    self.requestDownload(of: item.itemIdentifier)
                }
                if isIgnoreFile(item.filename) { self.applyIgnoreFiles(recheck: false) }
            }
        }
    }

    func deleteItem(identifier: NSFileProviderItemIdentifier, baseVersion version: NSFileProviderItemVersion,
                    options: NSFileProviderDeleteItemOptions, request: NSFileProviderRequest,
                    completionHandler: @escaping (Error?) -> Void) -> Progress {
        backend.cancelUploads(for: backendIdentifier(identifier))
        return backend.perform([
            "kind": "delete", "id": backendIdentifier(identifier),
            "content_version": String(decoding: version.contentVersion, as: UTF8.self),
            "metadata_version": String(decoding: version.metadataVersion, as: UTF8.self),
            "recursive": options.contains(.recursive),
        ]) { (result: Result<DeleteResult, Error>) in
            switch result {
            case .success(let value):
                completionHandler(nil)
                self.signalChanges()
                if value.ignoreChanged == true { self.applyIgnoreFiles() }
            case .failure(let error): completionHandler(error)
            }
        }
    }
}
