use super::*;
use cloudreve_api::models::uri::CrUri;

#[tokio::test]
async fn metadata_lookup_preserves_a_shared_ancestor_and_detects_share_removal() {
    let server = Server::new().await;
    let directory = tempfile::tempdir().unwrap();
    let store = store(directory.path(), &server.origin);
    let domain = store.config().unwrap().id;
    let mut folder = file("folder", "folder", true);
    folder.shared = Some(true);
    seed(&store, &folder);
    let mut child = file("child", "child.txt", false);
    child.path = format!("{}/child.txt", folder.path);
    server.resolve(&child, std::slice::from_ref(&folder));
    execute(store, Operation::Item { id: "0:child".into() }, Arc::default()).await.unwrap();
    let store = DomainStore::open(directory.path(), &domain, &CancellationToken::new()).unwrap();
    assert!(store.state().unwrap().items["1:folder"].shared);

    folder.shared = None;
    server.resolve(&folder, &[]);
    let result = execute(store, Operation::Item { id: "1:folder".into() }, Arc::default()).await.unwrap();
    assert_eq!(result["shared"], false);
    server.done();
}

#[tokio::test]
async fn failed_manual_reconciliation_retains_the_snapshot_and_requests_recovery() {
    let server = Server::new().await;
    let directory = tempfile::tempdir().unwrap();
    let store = store(directory.path(), &server.origin);
    let domain = store.config().unwrap().id;
    seed(&store, &file("a", "a.txt", false));
    let before = store.state().unwrap();
    server.error("/api/v4/file/info", 500);
    assert!(execute(store, Operation::Reconcile, Arc::default()).await.is_err());
    let store = DomainStore::open(directory.path(), &domain, &CancellationToken::new()).unwrap();
    let after = store.state().unwrap();
    assert_eq!(after.items, before.items);
    assert_eq!(after.anchor(), before.anchor());
    assert!(after.needs_reconcile);
    server.done();
}

#[test]
fn no_access_matches_windows_read_permission_instead_of_read_only_or_missing_capabilities() {
    let mut remote = file("folder", "folder", true);
    for permission in [None, Some(String::new())] {
        remote.permission = permission;
        assert!(
            !Item::from_remote(&remote, ROOT.into(), false)
                .unwrap()
                .no_access
        );
    }
    let mut permissions = Boolset::new();
    permissions.set(0, true);
    remote.permission = Some(permissions.to_base64());
    let read_only = Item::from_remote(&remote, ROOT.into(), false).unwrap();
    assert!(read_only.readable);
    assert!(!read_only.writable);
    assert!(!read_only.no_access);

    permissions.set(0, false);
    remote.permission = Some(permissions.to_base64());
    let denied = Item::from_remote(&remote, ROOT.into(), false).unwrap();
    assert!(!denied.readable);
    assert!(denied.no_access);

    remote.permission = None;
    remote.capability = None;
    let unknown = Item::from_remote(&remote, ROOT.into(), false).unwrap();
    assert!(!unknown.readable);
    assert!(!unknown.no_access);
    remote.permission = Some("invalid!".into());
    assert!(Item::from_remote(&remote, ROOT.into(), false).is_err());
}

#[cfg(target_os = "macos")]
#[tokio::test]
async fn sharing_only_updates_legacy_snapshots_and_the_metadata_version_without_changing_content() {
    use cloudreve_api::models::explorer::{FileEventData, FileEventType};
    let server = Server::new().await;
    let directory = tempfile::tempdir().unwrap();
    let store = store(directory.path(), &server.origin);
    let domain = store.config().unwrap().id;
    let mut remote = file("a", "a.txt", false);
    let (anchor, original) = seed(&store, &remote);
    let mut state = store.state().unwrap();
    state.initialized = true;
    let mut legacy = serde_json::to_value(state).unwrap();
    for item in legacy["items"].as_object_mut().unwrap().values_mut() {
        item.as_object_mut().unwrap().remove("shared");
        item.as_object_mut().unwrap().remove("no_access");
    }
    crate::store::atomic_write(&store.directory.join("state.json"), &legacy).unwrap();
    assert!(!store.state().unwrap().items["0:a"].shared);

    remote.shared = Some(true);
    server.resolve(&remote, &[]);
    crate::backend::apply_events(
        store,
        vec![FileEventData {
            event_type: FileEventType::Modify,
            file_id: "a".into(),
            from: "/a.txt".into(),
            to: String::new(),
        }],
        Arc::default(),
    )
    .await
    .unwrap();
    let store = DomainStore::open(directory.path(), &domain, &CancellationToken::new()).unwrap();
    let state = store.state().unwrap();
    let changes = state.changes(WORKING_SET, &anchor).unwrap();
    assert_eq!(changes.items.len(), 1);
    assert!(changes.items[0].shared);
    assert_ne!(changes.items[0].metadata_version, original.metadata_version);
    assert_eq!(changes.items[0].content_version, original.content_version);
    remote.shared = Some(false);
    assert_eq!(
        Item::from_remote(&remote, ROOT.into(), false)
            .unwrap()
            .metadata_version,
        original.metadata_version
    );
    server.done();
}

#[tokio::test]
async fn view_online_uses_cached_file_folder_and_root_locations_without_network_or_token_refresh() {
    let server = Server::new().await;
    let directory = tempfile::tempdir().unwrap();
    let store = store(directory.path(), &server.origin);
    let mut config = store.config().unwrap();
    config.user_id = "account-hint".into();
    config.credentials.access_expires = Some("2000-01-01T00:00:00Z".into());
    store.save_config(&config).unwrap();
    let mut remote = file("a", "report #%.txt", false);
    remote.path = CrUri::new("cloudreve://my/work")
        .unwrap()
        .join(&[&remote.name])
        .to_string();
    seed(&store, &remote);
    let mut state = store.state().unwrap();
    state.needs_reconcile = true;
    let folder = file("folder", "folder", true);
    state.upsert(Item::from_remote(&folder, ROOT.into(), false).unwrap());
    store.save_state(&state).unwrap();
    drop(store);

    for (id, path, open) in [
        ("0:a", "cloudreve://my/work", Some(remote.path.as_str())),
        ("1:folder", folder.path.as_str(), None),
        (ROOT, "cloudreve://my/work", None),
    ] {
        let store =
            DomainStore::open(directory.path(), &config.id, &CancellationToken::new()).unwrap();
        let result = execute(store, Operation::WebUrl { id: id.into() }, Arc::default())
            .await
            .unwrap();
        let url = reqwest::Url::parse(result["url"].as_str().unwrap()).unwrap();
        assert_eq!(url.origin().ascii_serialization(), server.origin);
        assert_eq!(url.path(), "/home");
        let query: BTreeMap<_, _> = url.query_pairs().collect();
        assert_eq!(query["path"], path);
        assert_eq!(query.get("open").map(|value| value.as_ref()), open);
        assert_eq!(query["user_hint"], "account-hint");
        assert_eq!(query.len(), if open.is_some() { 3 } else { 2 });
    }
    let store = DomainStore::open(directory.path(), &config.id, &CancellationToken::new()).unwrap();
    let error = execute(
        store,
        Operation::WebUrl {
            id: "local-unsynced".into(),
        },
        Arc::default(),
    )
    .await
    .unwrap_err();
    assert_eq!(ProviderError::from_error(&error).code, "no_such_item");
    assert!(server.done().is_empty());
}
