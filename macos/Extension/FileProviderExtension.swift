import FileProvider
import AppKit
import Foundation
import OSLog
import UniformTypeIdentifiers

final class FileProviderExtension: NSObject, NSFileProviderReplicatedExtension, NSFileProviderCustomAction {
    private let backend: Backend
    private let manager: NSFileProviderManager?
    private let logger = Logger(subsystem: "cloudreve.desktop.fileprovider", category: "extension")

    required init(domain: NSFileProviderDomain) {
        backend = Backend(domain: domain)
        manager = NSFileProviderManager(for: domain)
        super.init()
    }

    func invalidate() {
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

    private func scheduleRetries(_ ids: [String], manager: NSFileProviderManager,
                                 progress: Progress, completion: @escaping (Error?) -> Void) {
        func next(_ index: Int) {
            guard !progress.isCancelled else { completion(CocoaError(.userCancelled)); return }
            guard index < ids.count else { completion(nil); return }
            // Empty fields preserve native dirty fields without forcing a clean
            // file's contents to upload or a dataless file to download.
            manager.requestModification(of: [], forItemWithIdentifier: providerIdentifier(ids[index]), options: []) { error in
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
        return Enumerator(backend: backend, container: containerItemIdentifier)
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
                case .success(let item): completionHandler(destination, ProviderItem(item), nil)
                case .failure(let error): completionHandler(nil, nil, error)
                }
            }
        } catch {
            completionHandler(nil, nil, error)
            return Progress()
        }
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
            case .failure(let error):
                completionHandler(nil, [], false, error)
                self.signalChanges()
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
            case .failure(let error):
                completionHandler(nil, [], false, error)
                self.signalChanges()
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
        ]) { (result: Result<EmptyResult, Error>) in
            switch result {
            case .success:
                completionHandler(nil)
                self.signalChanges()
            case .failure(let error): completionHandler(error)
            }
        }
    }
}
