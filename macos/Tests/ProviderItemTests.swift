import FileProvider
import Foundation

@main
enum ProviderItemTests {
    static func main() throws {
        let data = try Data(contentsOf: URL(fileURLWithPath: CommandLine.arguments[1]))
        guard let info = try PropertyListSerialization.propertyList(from: data, format: nil) as? [String: Any],
              let configuration = info["NSExtension"] as? [String: Any],
              let decorations = configuration["NSFileProviderDecorations"] as? [[String: Any]],
              let actions = configuration["NSExtensionFileProviderActions"] as? [[String: Any]],
              let rule = actions.first(where: { $0["NSExtensionFileProviderActionIdentifier"] as? String == "cloudreve.view-online" })?["NSExtensionFileProviderActionActivationRule"] as? String,
              let syncRule = actions.first(where: { $0["NSExtensionFileProviderActionIdentifier"] as? String == "cloudreve.sync-now" })?["NSExtensionFileProviderActionActivationRule"] as? String,
              let conflictRule = actions.first(where: { $0["NSExtensionFileProviderActionIdentifier"] as? String == "cloudreve.resolve-conflict" })?["NSExtensionFileProviderActionActivationRule"] as? String else {
            fatalError("Missing File Provider declarations")
        }
        let categories = Dictionary(uniqueKeysWithValues: decorations.map {
            ($0["Identifier"] as! String, $0["Category"] as! String)
        })
        let activation = NSPredicate(format: rule)
        let syncActivation = NSPredicate(format: syncRule)
        let conflictActivation = NSPredicate(format: conflictRule)
        func action(_ id: String) throws -> NSPredicate {
            guard let rule = actions.first(where: { $0["NSExtensionFileProviderActionIdentifier"] as? String == id })?["NSExtensionFileProviderActionActivationRule"] as? String else {
                throw CocoaError(.coderValueNotFound)
            }
            return NSPredicate(format: rule)
        }
        let fileSync = try action(ManualSyncAction.file.rawValue)
        let folderSync = try action(ManualSyncAction.folder.rawValue)
        let parentSync = try action(ManualSyncAction.parent.rawValue)
        let selectedSync = try action(ManualSyncAction.selected.rawValue)
        for folder in [false, true] {
            for shared in [false, true] {
                for noAccess in [false, true] {
                  for conflict in [false, true] {
                    let remote = RemoteItem(
                        id: folder ? "1:folder" : "0:file", remoteId: "item", parentId: "root",
                        name: "item", uri: "cloudreve://my/item", folder: folder, size: 0,
                        created: "", modified: "", contentVersion: "v1", metadataVersion: "m1",
                        readable: !noAccess, writable: false, renameable: false, reparentable: false,
                        deletable: false, creatable: false, shared: shared, noAccess: noAccess, conflictId: conflict ? "conflict-id" : nil,
                        keepDownloaded: shared, ignoreChanged: nil
                    )
                    let item = ProviderItem(remote)
                    assert(item.contentPolicy == (shared ? .downloadEagerlyAndKeepDownloaded : .inherited))
                    // Finder evaluates against its item dictionary, including this
                    // compatibility UTI string, not an unavailable macOS item property.
                    let fields: [String: Any] = [
                        "typeIdentifier": item.contentType.identifier,
                        "itemIdentifier": item.itemIdentifier.rawValue,
                    ]
                    let selection = ["fileproviderItems": [fields]]
                    assert(fileSync.evaluate(with: selection) == !folder)
                    assert(folderSync.evaluate(with: selection) == folder)
                    assert(parentSync.evaluate(with: selection) == !folder)
                    assert(!selectedSync.evaluate(with: selection))
                    let ids = (item.decorations ?? []).map(\.rawValue)
                    assert(ids.allSatisfy { categories[$0] != nil })
                    let overlay = ids.first { categories[$0] == "Badge" }
                    assert(overlay == (conflict ? "cloudreve.conflict" : noAccess ? "cloudreve.no-access" : shared && !folder ? "cloudreve.shared-file" : nil))
                    assert(ids.contains("cloudreve.shared-folder") == (shared && folder))
                    assert(ids.contains("cloudreve.shared-label") == shared)
                    assert(!activation.evaluate(with: ["fileproviderItems": []]))
                    assert(activation.evaluate(with: ["fileproviderItems": [item]]))
                    assert(!activation.evaluate(with: ["fileproviderItems": [item, item]]))
                    assert(!syncActivation.evaluate(with: ["fileproviderItems": []]))
                    assert(syncActivation.evaluate(with: ["fileproviderItems": [item]]))
                    assert(syncActivation.evaluate(with: ["fileproviderItems": [item, item]]))
                    assert(conflictActivation.evaluate(with: ["fileproviderItems": [item]]) == conflict)
                    assert(!conflictActivation.evaluate(with: ["fileproviderItems": [item, item]]))
                  }
                }
            }
        }
        let folder: [String: Any] = ["typeIdentifier": "public.folder", "itemIdentifier": "1:folder"]
        let file: [String: Any] = ["typeIdentifier": "public.plain-text", "itemIdentifier": "0:file"]
        let root: [String: Any] = ["typeIdentifier": "public.folder", "itemIdentifier": NSFileProviderItemIdentifier.rootContainer.rawValue]
        assert(!folderSync.evaluate(with: ["fileproviderItems": [root]]))
        assert(syncActivation.evaluate(with: ["fileproviderItems": [root]]))
        assert(selectedSync.evaluate(with: ["fileproviderItems": [file, folder]]))
        assert(!parentSync.evaluate(with: ["fileproviderItems": [file, folder]]))
        assert(parentSync.evaluate(with: ["fileproviderItems": [file, file]]))
        for rule in [fileSync, folderSync, parentSync, selectedSync] {
            assert(!rule.evaluate(with: ["fileproviderItems": []]))
        }
        for (action, ids, parents) in [
            (ManualSyncAction.file, ["0:file"], false),
            (.folder, ["1:folder"], false),
            (.selected, ["0:file", "1:folder"], false),
            (.parent, ["0:file", "0:other"], true),
        ] {
            let operation = try action.operation(for: ids.map(providerIdentifier))
            assert(operation["kind"] as? String == "sync_items")
            assert(operation["ids"] as? [String] == ids)
            assert(operation["parents"] as? Bool == parents)
        }
        let driveOperation = try ManualSyncAction.drive.operation(for: [.rootContainer])
        assert(driveOperation["kind"] as? String == "reconcile")
        for action in ManualSyncAction.allCases {
            do {
                _ = try action.operation(for: [])
                assertionFailure("Empty selection must be rejected")
            } catch {}
        }
        do {
            _ = try ManualSyncAction.file.operation(for: [.rootContainer])
            assertionFailure("File synchronization must not become a whole-drive operation")
        } catch {}
        let next = EnumerationPage.data(anchor: "epoch:7", offset: 400, byDate: true)
        assert(EnumerationPage(next) == EnumerationPage(anchor: "epoch:7", offset: 400, byDate: true))
        assert(EnumerationPage(NSFileProviderPage(NSFileProviderPage.initialPageSortedByName as Data)) == EnumerationPage())
        assert(EnumerationPage(NSFileProviderPage(Data("epoch:7|-1|name".utf8))) == nil)
        print("Finder decoration priority and single-selection action predicates passed")
    }
}
