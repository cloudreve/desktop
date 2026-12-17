import FileProvider
import Foundation
import OSLog

final class Enumerator: NSObject, NSFileProviderEnumerator {
    private let backend: Backend
    private let container: String
    private let onItems: ([RemoteItem]) -> Void
    private let queue = DispatchQueue(label: "org.cloudreve.file-provider.enumerator")
    private var progress: Progress?
    private var invalidated = false

    init(backend: Backend, container: NSFileProviderItemIdentifier, onItems: @escaping ([RemoteItem]) -> Void) {
        self.backend = backend
        self.onItems = onItems
        self.container = backendIdentifier(container)
    }

    func invalidate() {
        queue.async {
            self.invalidated = true
            self.progress?.cancel()
        }
    }

    func enumerateItems(for observer: NSFileProviderEnumerationObserver, startingAt page: NSFileProviderPage) {
        queue.async {
            guard !self.invalidated else { observer.finishEnumeratingWithError(CocoaError(.userCancelled)); return }
            guard let page = EnumerationPage(page) else {
                observer.finishEnumeratingWithError(NSFileProviderError(.pageExpired)); return
            }
            self.progress = self.backend.perform(["kind": "enumerate", "container": self.container]) { (result: Result<EnumerationResult, Error>) in
                self.queue.async {
                    switch result {
                    case .success(let value):
                        guard !self.invalidated, page.anchor == nil || page.anchor == value.anchor,
                              page.offset <= value.items.count else {
                            observer.finishEnumeratingWithError(NSFileProviderError(.pageExpired)); return
                        }
                        let items = value.items.sorted {
                            let order = page.byDate ? $1.modified.compare($0.modified) : $0.name.localizedStandardCompare($1.name)
                            return order == .orderedSame ? $0.id < $1.id : order == .orderedAscending
                        }
                        // Every page lists the folder again, so send few. macOS allows 100 times its suggestion.
                        let end = min(page.offset + (observer.suggestedPageSize ?? 200) * 50, items.count)
                        observer.didEnumerate(items[page.offset..<end].map(ProviderItem.init))
                        observer.finishEnumerating(upTo: end < items.count
                            ? EnumerationPage.data(anchor: value.anchor, offset: end, byDate: page.byDate) : nil)
                        if page.offset == 0 { self.onItems(value.items) }
                    case .failure(let error): observer.finishEnumeratingWithError(error)
                    }
                }
            }
        }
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
                        self.onItems(value.items)
                    case .failure(let error): observer.finishEnumeratingWithError(error)
                    }
                }
            }
        }
    }
}
