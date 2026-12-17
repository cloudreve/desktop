import FileProvider
import Foundation
import UniformTypeIdentifiers

struct RemoteItem: Decodable {
    let id: String
    let remoteId: String
    let parentId: String
    let name: String
    let uri: String
    let folder: Bool
    let size: Int64
    let created: String
    let modified: String
    let contentVersion: String
    let metadataVersion: String
    let readable: Bool
    let writable: Bool
    let renameable: Bool
    let reparentable: Bool
    let deletable: Bool
    let creatable: Bool
    let shared: Bool
    let noAccess: Bool
    let conflictId: String?
    let keepDownloaded: Bool
    let ignoreChanged: Bool?
}

/// Keep in step with IGNORE_FILES in drive/ignore.rs.
func isIgnoreFile(_ name: String) -> Bool {
    [".ignore", ".cloudreveignore"].contains(name.lowercased())
}

func backendIdentifier(_ identifier: NSFileProviderItemIdentifier) -> String {
    switch identifier {
    case .rootContainer: return "root"
    case .workingSet: return "working-set"
    default: return identifier.rawValue
    }
}

func providerIdentifier(_ identifier: String) -> NSFileProviderItemIdentifier {
    identifier == "root" ? .rootContainer : NSFileProviderItemIdentifier(identifier)
}

enum ManualSyncAction: String, CaseIterable {
    case file = "cloudreve.sync-file"
    case folder = "cloudreve.sync-folder"
    case selected = "cloudreve.sync-selected"
    case parent = "cloudreve.sync-parent"
    case drive = "cloudreve.sync-now"

    func operation(for identifiers: [NSFileProviderItemIdentifier]) throws -> [String: Any] {
        let ids = identifiers.map(backendIdentifier)
        let valid: Bool
        switch self {
        case .file: valid = ids.count == 1 && ids[0].hasPrefix("0:")
        case .folder: valid = ids.count == 1 && ids[0].hasPrefix("1:")
        case .selected: valid = ids.count > 1
        case .parent: valid = !ids.isEmpty && ids.allSatisfy { $0.hasPrefix("0:") }
        case .drive: valid = !ids.isEmpty
        }
        guard valid else { throw CocoaError(.featureUnsupported) }
        return self == .drive ? ["kind": "reconcile"] :
            ["kind": "sync_items", "ids": ids, "parents": self == .parent]
    }
}

final class ProviderItem: NSObject, NSFileProviderItem, NSFileProviderItemDecorating {
    let remote: RemoteItem
    init(_ remote: RemoteItem) { self.remote = remote }
    var itemIdentifier: NSFileProviderItemIdentifier { providerIdentifier(remote.id) }
    var parentItemIdentifier: NSFileProviderItemIdentifier { providerIdentifier(remote.parentId) }
    var filename: String { remote.name }
    var documentSize: NSNumber? { NSNumber(value: remote.size) }
    var contentType: UTType {
        remote.folder ? .folder : (UTType(filenameExtension: (remote.name as NSString).pathExtension) ?? .data)
    }
    var itemVersion: NSFileProviderItemVersion {
        NSFileProviderItemVersion(contentVersion: Data(remote.contentVersion.utf8),
                                  metadataVersion: Data(remote.metadataVersion.utf8))
    }
    var capabilities: NSFileProviderItemCapabilities {
        var result: NSFileProviderItemCapabilities = []
        if remote.readable { result.insert(.allowsReading) }
        if remote.folder && remote.readable { result.insert(.allowsContentEnumerating) }
        if remote.creatable { result.insert(.allowsAddingSubItems) }
        if remote.writable { result.insert(.allowsWriting) }
        if remote.renameable { result.insert(.allowsRenaming) }
        if remote.reparentable { result.insert(.allowsReparenting) }
        if remote.deletable { result.insert(.allowsDeleting) }
        return result
    }
    var contentPolicy: NSFileProviderContentPolicy {
        if remote.keepDownloaded { return .downloadEagerlyAndKeepDownloaded }
        return itemIdentifier == .rootContainer ? .downloadLazily : .inherited
    }
    var userInfo: [AnyHashable: Any]? { ["cloudreveConflict": remote.conflictId != nil] }
    var decorations: [NSFileProviderItemDecorationIdentifier]? {
        var result: [NSFileProviderItemDecorationIdentifier] = []
        if remote.conflictId != nil {
            result.append(NSFileProviderItemDecorationIdentifier("cloudreve.conflict"))
        }
        if remote.noAccess {
            result.append(NSFileProviderItemDecorationIdentifier("cloudreve.no-access"))
        }
        if remote.shared {
            result.append(NSFileProviderItemDecorationIdentifier(remote.folder ? "cloudreve.shared-folder" : "cloudreve.shared-file"))
            result.append(NSFileProviderItemDecorationIdentifier("cloudreve.shared-label"))
        }
        return result
    }
    var creationDate: Date? { parseDate(remote.created) }
    var contentModificationDate: Date? { parseDate(remote.modified) }

    private func parseDate(_ value: String) -> Date? {
        let formatter = ISO8601DateFormatter()
        formatter.formatOptions = [.withInternetDateTime, .withFractionalSeconds]
        if let date = formatter.date(from: value) { return date }
        formatter.formatOptions = [.withInternetDateTime]
        return formatter.date(from: value)
    }
}

/// Where the next page starts. macOS asks a new enumerator for every page, so the page itself has to
/// say all of it. It expires when the drive changes in between.
struct EnumerationPage: Equatable {
    var anchor: String?
    var offset = 0
    var byDate = false
}

extension EnumerationPage {
    init?(_ page: NSFileProviderPage) {
        if page.rawValue == NSFileProviderPage.initialPageSortedByName as Data { self.init(); return }
        if page.rawValue == NSFileProviderPage.initialPageSortedByDate as Data { self.init(byDate: true); return }
        let parts = String(decoding: page.rawValue, as: UTF8.self).split(separator: "|")
        guard parts.count == 3, let offset = Int(parts[1]), offset >= 0 else { return nil }
        self.init(anchor: String(parts[0]), offset: offset, byDate: parts[2] == "date")
    }

    static func data(anchor: String, offset: Int, byDate: Bool) -> NSFileProviderPage {
        NSFileProviderPage(Data("\(anchor)|\(offset)|\(byDate ? "date" : "name")".utf8))
    }
}
