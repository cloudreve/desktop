import FileProvider
import Foundation
import OSLog

final class Enumerator: NSObject, NSFileProviderEnumerator {
    private let backend: Backend
    private let container: String
    private let queue = DispatchQueue(label: "org.cloudreve.file-provider.enumerator")
    private var pageItems: [RemoteItem]?
    private var pageToken = UUID().uuidString
    private var progress: Progress?
    private var invalidated = false

    init(backend: Backend, container: NSFileProviderItemIdentifier) {
        self.backend = backend
        self.container = backendIdentifier(container)
    }

    func invalidate() {
        queue.async {
            self.invalidated = true
            self.progress?.cancel()
            self.pageItems = nil
        }
    }

    func enumerateItems(for observer: NSFileProviderEnumerationObserver, startingAt page: NSFileProviderPage) {
        queue.async {
            guard !self.invalidated else { observer.finishEnumeratingWithError(CocoaError(.userCancelled)); return }
            let sortedByDate = page.rawValue == NSFileProviderPage.initialPageSortedByDate as Data
            if page.rawValue == NSFileProviderPage.initialPageSortedByName as Data || sortedByDate {
                self.progress = self.backend.perform(["kind": "enumerate", "container": self.container]) { (result: Result<EnumerationResult, Error>) in
                    self.queue.async {
                        switch result {
                        case .success(let value):
                            self.pageItems = value.items.sorted {
                                sortedByDate ? $0.modified > $1.modified :
                                    $0.name.localizedStandardCompare($1.name) == .orderedAscending
                            }
                            self.pageToken = UUID().uuidString
                            self.sendPage(observer, offset: 0)
                        case .failure(let error): observer.finishEnumeratingWithError(error)
                        }
                    }
                }
            } else {
                let parts = String(decoding: page.rawValue, as: UTF8.self).split(separator: ":")
                guard parts.count == 2, parts[0] == self.pageToken, let offset = Int(parts[1]) else {
                    observer.finishEnumeratingWithError(NSFileProviderError(.pageExpired)); return
                }
                self.sendPage(observer, offset: offset)
            }
        }
    }

    private func sendPage(_ observer: NSFileProviderEnumerationObserver, offset: Int) {
        guard !invalidated, let items = pageItems, offset >= 0, offset <= items.count else {
            observer.finishEnumeratingWithError(NSFileProviderError(.pageExpired)); return
        }
        let end = min(offset + 200, items.count)
        observer.didEnumerate(items[offset..<end].map(ProviderItem.init))
        let next = end < items.count ? NSFileProviderPage(Data("\(pageToken):\(end)".utf8)) : nil
        observer.finishEnumerating(upTo: next)
    }

    func currentSyncAnchor(completionHandler: @escaping (NSFileProviderSyncAnchor?) -> Void) {
        backend.perform(["kind": "anchor"]) { (result: Result<AnchorResult, Error>) in
            switch result {
            case .success(let value): completionHandler(NSFileProviderSyncAnchor(Data(value.anchor.utf8)))
            case .failure: completionHandler(nil)
            }
        }
    }

    func enumerateChanges(for observer: NSFileProviderChangeObserver, from anchor: NSFileProviderSyncAnchor) {
        queue.async {
            guard !self.invalidated else { observer.finishEnumeratingWithError(CocoaError(.userCancelled)); return }
            self.progress = self.backend.perform([
                "kind": "changes", "container": self.container,
                "anchor": String(decoding: anchor.rawValue, as: UTF8.self),
            ]) { (result: Result<ChangeResult, Error>) in
                self.queue.async {
                    guard !self.invalidated else { observer.finishEnumeratingWithError(CocoaError(.userCancelled)); return }
                    switch result {
                    case .success(let value):
                        observer.didUpdate(value.items.map(ProviderItem.init))
                        observer.didDeleteItems(withIdentifiers: value.deleted.map(providerIdentifier))
                        observer.finishEnumeratingChanges(upTo: NSFileProviderSyncAnchor(Data(value.anchor.utf8)), moreComing: value.moreComing)
                    case .failure(let error): observer.finishEnumeratingWithError(error)
                    }
                }
            }
        }
    }
}
