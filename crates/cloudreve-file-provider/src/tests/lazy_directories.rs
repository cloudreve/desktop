use super::*;
use crate::backend;
use cloudreve_api::models::{
    explorer::{FileEventData, FileEventType},
    uri::CrUri,
};

fn nested(id: &str, name: &str, parent: &str, folder: bool) -> FileResponse {
    let mut result = file(id, name, folder);
    result.path = CrUri::new(parent).unwrap().join(&[name]).to_string();
    result
}

fn setup(server: &Server) -> (tempfile::TempDir, String) {
    let directory = tempfile::tempdir().unwrap();
    let store = store(directory.path(), &server.origin);
    let id = store.config().unwrap().id;
    drop(store);
    (directory, id)
}

fn reopen(directory: &tempfile::TempDir, id: &str) -> DomainStore {
    DomainStore::open(directory.path(), id, &CancellationToken::new()).unwrap()
}

async fn enumerate(
    directory: &tempfile::TempDir,
    id: &str,
    container: &str,
) -> anyhow::Result<Value> {
    execute(
        reopen(directory, id),
        Operation::Enumerate {
            container: container.into(),
        },
        Arc::default(),
    )
    .await
}

fn enumerate_root(server: &Server, children: Vec<FileResponse>) {
    server.reply("/api/v4/file/info", file("root", "work", true));
    server.reply("/api/v4/file", listing(children));
}

fn notification(id: &str, path: &str) -> FileEventData {
    FileEventData {
        event_type: FileEventType::Create,
        file_id: id.into(),
        from: path.into(),
        to: String::new(),
    }
}

fn list_uris(requests: &[Recorded]) -> Vec<&str> {
    requests
        .iter()
        .filter(|request| request.path == "/api/v4/file")
        .map(|request| request.query["uri"].as_str())
        .collect()
}

#[tokio::test]
async fn selected_file_sync_does_not_refresh_siblings_or_clear_a_domain_wide_gap() {
    let server = Server::new().await;
    let (directory, id) = setup(&server);
    let store = reopen(&directory, &id);
    let remote = file("a", "a.txt", false);
    seed(&store, &remote);
    let sibling = Item::from_remote(&file("b", "b.txt", false), ROOT.into(), false).unwrap();
    let mut before = store.state().unwrap();
    before.initialized = true;
    before.needs_reconcile = true;
    before.upsert(sibling.clone());
    store.save_state(&before).unwrap();
    drop(store);

    let mut updated = remote;
    updated.primary_entity = Some("v2".into());
    server.resolve(&updated, &[]);
    let result = execute(reopen(&directory, &id), Operation::SyncItems {
        ids: vec!["0:a".into(), "0:a".into()], parents: false,
    }, Arc::default()).await.unwrap();
    let after = reopen(&directory, &id).state().unwrap();
    assert_eq!(after.items["0:a"].content_version, "v2");
    assert_eq!(after.items["0:b"], sibling);
    assert!(after.needs_reconcile);
    assert_eq!(result["domain_wide"], false);
    assert_eq!(result["retry_ids"], json!(["0:a"]));
    assert!(list_uris(&server.done()).is_empty());
}

#[tokio::test]
async fn manual_sync_does_not_restart_an_ambiguous_compound_write() {
    use crate::model::{MutationPhase, MutationRecord};
    let server = Server::new().await;
    let (directory, id) = setup(&server);
    let store = reopen(&directory, &id);
    let remote = file("a", "a.txt", false);
    let (_, item) = seed(&store, &remote);
    let record = MutationRecord {
        key: "ambiguous".into(), base_content: item.content_version.clone(),
        base_metadata: item.metadata_version.clone(), original: item.clone(),
        expected: item.clone(), undo: vec![], pending: None,
        phase: MutationPhase::Failed, error: Some("A previous rollback needs manual recovery".into()),
    };
    let mut state = store.state().unwrap();
    state.mutations.insert(item.id.clone(), record.clone());
    store.save_state(&state).unwrap();
    drop(store);
    server.resolve(&remote, &[]);
    let result = execute(reopen(&directory, &id), Operation::SyncItems {
        ids: vec![item.id.clone()], parents: false,
    }, Arc::default()).await.unwrap();
    assert_eq!(result["retry_ids"], json!([]));
    assert_eq!(reopen(&directory, &id).state().unwrap().mutations[&item.id], record);
    assert!(server.done().iter().all(|request| request.path == "/api/v4/file/info"));
}

#[tokio::test]
async fn folder_sync_deduplicates_overlapping_selections_and_only_relists_populated_descendants() {
    let server = Server::new().await;
    let (directory, id) = setup(&server);
    let store = reopen(&directory, &id);
    let branch = file("branch", "branch", true);
    seed(&store, &branch);
    let deep = nested("deep", "deep", &branch.path, true);
    let unseen = nested("unseen", "unseen", &branch.path, true);
    let leaf = nested("leaf", "leaf.txt", &deep.path, false);
    let other = file("other", "branch-other", true);
    let mut before = store.state().unwrap();
    before.initialized = true;
    for (remote, parent) in [(&deep, "1:branch"), (&unseen, "1:branch"), (&leaf, "1:deep"), (&other, ROOT)] {
        before.upsert(Item::from_remote(remote, parent.into(), false).unwrap());
    }
    before.enumerated_directories.extend(["1:branch".into(), "1:deep".into(), "1:other".into()]);
    store.save_state(&before).unwrap();
    drop(store);
    let mut updated = leaf.clone();
    updated.primary_entity = Some("v2".into());
    let new_file = nested("new", "new.txt", &branch.path, false);
    server.resolve(&branch, &[]);
    server.reply("/api/v4/file", listing(vec![deep.clone(), unseen, new_file]));
    server.reply("/api/v4/file/info", &deep);
    server.reply("/api/v4/file/info", &branch);
    server.reply("/api/v4/file", listing(vec![updated]));
    let result = execute(reopen(&directory, &id), Operation::SyncItems {
        ids: vec!["1:branch".into(), "1:branch".into(), "1:deep".into(), "0:leaf".into()], parents: false,
    }, Arc::default()).await.unwrap();
    let after = reopen(&directory, &id).state().unwrap();
    assert_eq!(after.items["0:leaf"].content_version, "v2");
    assert!(after.items.contains_key("0:new"));
    assert_eq!(after.items["1:other"], before.items["1:other"]);
    assert_eq!(after.enumerated_directories, before.enumerated_directories);
    assert!(!result["retry_ids"].as_array().unwrap().contains(&json!("0:new")));
    assert_eq!(list_uris(&server.done()), [branch.path.as_str(), deep.path.as_str()]);
}

#[tokio::test]
async fn containing_folder_sync_deduplicates_parents_and_discovers_siblings_without_expanding_new_folders() {
    let server = Server::new().await;
    let (directory, id) = setup(&server);
    let store = reopen(&directory, &id);
    let parent = file("parent", "parent", true);
    seed(&store, &parent);
    let a = nested("a", "a.txt", &parent.path, false);
    let b = nested("b", "b.txt", &parent.path, false);
    let mut state = store.state().unwrap();
    state.initialized = true;
    state.enumerated_directories.insert("1:parent".into());
    for child in [&a, &b] { state.upsert(Item::from_remote(child, "1:parent".into(), false).unwrap()); }
    store.save_state(&state).unwrap();
    drop(store);
    server.resolve(&parent, &[]);
    server.reply("/api/v4/file", listing(vec![a, b, nested("new", "new", &parent.path, true)]));
    execute(reopen(&directory, &id), Operation::SyncItems {
        ids: vec!["0:a".into(), "0:b".into()], parents: true,
    }, Arc::default()).await.unwrap();
    let state = reopen(&directory, &id).state().unwrap();
    assert!(state.items.contains_key("1:new"));
    assert!(!state.enumerated_directories.contains("1:new"));
    assert_eq!(list_uris(&server.done()), [parent.path.as_str()]);
}

#[tokio::test]
async fn syncing_an_unvisited_folder_only_refreshes_known_identities() {
    let server = Server::new().await;
    let (directory, id) = setup(&server);
    let store = reopen(&directory, &id);
    let folder = file("folder", "folder", true);
    seed(&store, &folder);
    let mut state = store.state().unwrap();
    state.initialized = true;
    store.save_state(&state).unwrap();
    drop(store);
    server.resolve(&folder, &[]);
    execute(reopen(&directory, &id), Operation::SyncItems { ids: vec!["1:folder".into()], parents: false }, Arc::default()).await.unwrap();
    assert_eq!(reopen(&directory, &id).state().unwrap().enumerated_directories, state.enumerated_directories);
    assert!(list_uris(&server.done()).is_empty());
}

#[tokio::test]
async fn scoped_folder_deletion_keeps_a_child_moved_elsewhere_and_does_not_publish_partial_failures() {
    let server = Server::new().await;
    let (directory, id) = setup(&server);
    let store = reopen(&directory, &id);
    let folder = file("folder", "folder", true);
    seed(&store, &folder);
    let mut state = store.state().unwrap();
    state.initialized = true;
    state.upsert(Item::from_remote(&nested("child", "child.txt", &folder.path, false), "1:folder".into(), false).unwrap());
    state.enumerated_directories.insert("1:folder".into());
    store.save_state(&state).unwrap();
    drop(store);
    server.reply("/api/v4/file/info", file("root", "work", true));
    server.error("/api/v4/file/info", 500);
    assert!(execute(reopen(&directory, &id), Operation::SyncItems { ids: vec!["1:folder".into()], parents: false }, Arc::default()).await.is_err());
    assert_eq!(reopen(&directory, &id).state().unwrap(), state);
    server.reply("/api/v4/file/info", file("root", "work", true));
    server.error("/api/v4/file/info", 404);
    server.reply("/api/v4/file/info", file("child", "child.txt", false));
    let result = execute(reopen(&directory, &id), Operation::SyncItems { ids: vec!["1:folder".into()], parents: false }, Arc::default()).await.unwrap();
    let after = reopen(&directory, &id).state().unwrap();
    assert!(!after.items.contains_key("1:folder"));
    assert_eq!(after.items["0:child"].parent_id, ROOT);
    assert_eq!(result["retry_ids"], json!(["0:child"]));
    assert!(!after.enumerated_directories.contains("1:folder"));
    assert!(list_uris(&server.done()).is_empty());
}

#[tokio::test]
async fn invalid_selections_never_fall_back_to_whole_drive_reconciliation() {
    let server = Server::new().await;
    let (directory, id) = setup(&server);
    {
        let store = reopen(&directory, &id);
        seed(&store, &file("a", "a.txt", false));
    }
    for ids in [vec![], vec!["unknown".into()], vec!["root".into(), "unknown".into()]] {
        assert!(execute(reopen(&directory, &id), Operation::SyncItems { ids, parents: false }, Arc::default()).await.is_err());
    }
    assert!(server.done().is_empty());
}

#[tokio::test]
async fn syncing_the_containing_root_has_whole_drive_semantics_without_eager_population() {
    let server = Server::new().await;
    let (directory, id) = setup(&server);
    let store = reopen(&directory, &id);
    let a = file("a", "a.txt", false);
    seed(&store, &a);
    let mut before = store.state().unwrap();
    before.initialized = true;
    before.needs_reconcile = true;
    store.save_state(&before).unwrap();
    drop(store);
    enumerate_root(&server, vec![a, file("new", "new", true)]);
    let result = execute(reopen(&directory, &id), Operation::SyncItems {
        ids: vec!["0:a".into()], parents: true,
    }, Arc::default()).await.unwrap();
    let after = reopen(&directory, &id).state().unwrap();
    assert_eq!(result["domain_wide"], true);
    assert!(!after.needs_reconcile);
    assert!(after.items.contains_key("1:new"));
    assert_eq!(after.enumerated_directories, before.enumerated_directories);
    assert_eq!(list_uris(&server.done()), ["cloudreve://my/work"]);
}

#[tokio::test]
async fn manual_sync_recovers_missed_changes_without_discovering_unvisited_subtrees_or_downloading() {
    let server = Server::new().await;
    let (directory, id) = setup(&server);
    let branch = file("branch", "branch", true);
    let unseen = file("unseen", "unseen", true);
    enumerate_root(&server, vec![branch.clone(), unseen.clone()]);
    enumerate(&directory, &id, ROOT).await.unwrap();
    let deep = nested("deep", "deep", &branch.path, true);
    let old = nested("old", "old.txt", &branch.path, false);
    server.resolve(&branch, &[]);
    server.reply("/api/v4/file", listing(vec![deep.clone(), old]));
    enumerate(&directory, &id, "1:branch").await.unwrap();
    let before = reopen(&directory, &id).state().unwrap();
    let request_count = server.state.requests.lock().unwrap().len();

    let new = nested("new", "new.txt", &branch.path, false);
    server.resolve(&branch, &[]);
    server.reply("/api/v4/file", listing(vec![deep, new]));
    server.reply("/api/v4/file", listing(vec![branch, unseen]));
    server.error("/api/v4/file/info", 404);
    execute(reopen(&directory, &id), Operation::Reconcile, Arc::default()).await.unwrap();
    let after = reopen(&directory, &id).state().unwrap();
    assert_eq!(after.enumerated_directories, before.enumerated_directories);
    assert!(after.items.contains_key("0:new"));
    assert!(!after.items.contains_key("0:old"));
    assert_eq!(after.changes(WORKING_SET, &before.anchor()).unwrap().deleted, ["0:old"]);
    assert!(!after.needs_reconcile);
    let requests = server.done();
    let manual_requests = &requests[request_count..];
    assert_eq!(list_uris(manual_requests), ["cloudreve://my/work/branch", "cloudreve://my/work"]);
    assert!(manual_requests.iter().all(|request|
        request.path == "/api/v4/file/info" || request.path == "/api/v4/file"
    ));
}

#[tokio::test]
async fn locally_created_folder_receives_remote_children_without_first_enumeration() {
    let server = Server::new().await;
    let (directory, id) = setup(&server);
    enumerate_root(&server, vec![]);
    enumerate(&directory, &id, ROOT).await.unwrap();
    let folder = file("local", "local", true);
    server.reply("/api/v4/file/info", file("root", "work", true));
    server.reply("/api/v4/file/create", &folder);
    execute(
        reopen(&directory, &id),
        Operation::Create {
            request_id: "local-folder-template".into(),
            parent: ROOT.into(),
            name: "local".into(),
            folder: true,
            contents: None,
        },
        Arc::default(),
    )
    .await
    .unwrap();
    let before = reopen(&directory, &id).state().unwrap();
    assert!(before.enumerated_directories.contains("1:local"));

    let child = nested("child", "remote.txt", &folder.path, false);
    server.resolve(&child, std::slice::from_ref(&folder));
    backend::apply_events(
        reopen(&directory, &id),
        vec![notification("child", "/local/remote.txt")],
        Arc::default(),
    )
    .await
    .unwrap();
    let changes = execute(
        reopen(&directory, &id),
        Operation::Changes {
            container: WORKING_SET.into(),
            anchor: before.anchor(),
        },
        Arc::default(),
    )
    .await
    .unwrap();
    assert!(
        changes["items"]
            .as_array()
            .unwrap()
            .iter()
            .any(|item| item["id"] == "0:child")
    );
    assert_eq!(list_uris(&server.done()), ["cloudreve://my/work"]);
}

#[tokio::test]
async fn legacy_local_folder_recovery_reconciles_missed_children_without_remounting() {
    use crate::store::CreateRecord;
    let server = Server::new().await;
    let (directory, id) = setup(&server);
    let store = reopen(&directory, &id);
    let folder = file("local", "local", true);
    let (_, item) = seed(&store, &folder);
    let mut state = store.state().unwrap();
    state.initialized = true;
    state.creates.insert(
        "completed-local-creation".into(),
        CreateRecord {
            uri: item.uri.clone(),
            digest: "folder".into(),
            item: Some(item),
            complete: true,
        },
    );
    let old_anchor = state.anchor();
    let mut legacy = serde_json::to_value(state).unwrap();
    legacy["format"] = json!(1);
    crate::store::atomic_write(&store.directory.join("state.json"), &legacy).unwrap();
    drop(store);

    // Opening the old journal upgrades scope without changing the synchronization anchor.
    let current = execute(reopen(&directory, &id), Operation::Anchor, Arc::default())
        .await
        .unwrap();
    assert_eq!(current["anchor"], old_anchor);
    let upgraded = reopen(&directory, &id).state().unwrap();
    assert!(upgraded.enumerated_directories.contains("1:local"));
    assert!(upgraded.needs_reconcile);

    let child = nested("child", "missed.txt", &folder.path, false);
    server.reply("/api/v4/file/info", file("root", "work", true));
    server.reply("/api/v4/file/info", &folder);
    server.reply("/api/v4/file", listing(vec![child]));
    server.reply("/api/v4/file", listing(vec![folder]));
    let changes = execute(
        reopen(&directory, &id),
        Operation::Changes {
            container: WORKING_SET.into(),
            anchor: old_anchor,
        },
        Arc::default(),
    )
    .await
    .unwrap();
    assert!(
        changes["items"]
            .as_array()
            .unwrap()
            .iter()
            .any(|item| item["id"] == "0:child")
    );
    assert_eq!(changes["deleted"], json!([]));
    assert!(!reopen(&directory, &id).state().unwrap().needs_reconcile);
    server.done();
}

#[tokio::test]
async fn initial_working_set_and_subscription_do_not_enumerate_any_directory() {
    let server = Server::new().await;
    let (directory, id) = setup(&server);
    server.reply("/api/v4/file/info", file("root", "work", true));
    backend::reconcile(reopen(&directory, &id), Arc::default())
        .await
        .unwrap();
    let empty = enumerate(&directory, &id, WORKING_SET).await.unwrap();
    assert_eq!(empty["items"], json!([]));
    assert!(
        reopen(&directory, &id)
            .state()
            .unwrap()
            .enumerated_directories
            .is_empty()
    );

    let branch = file("branch", "branch", true);
    enumerate_root(&server, vec![branch, file("a", "a.txt", false)]);
    let root = enumerate(&directory, &id, ROOT).await.unwrap();
    assert_eq!(root["items"].as_array().unwrap().len(), 2);
    let state = reopen(&directory, &id).state().unwrap();
    assert_eq!(
        state.enumerated_directories,
        std::collections::BTreeSet::from([ROOT.into()])
    );
    assert_eq!(state.items.len(), 3);

    // Both a new enumerator and the working set reuse the persisted shallow snapshot.
    assert_eq!(enumerate(&directory, &id, ROOT).await.unwrap(), root);
    assert_eq!(
        enumerate(&directory, &id, WORKING_SET).await.unwrap()["items"],
        root["items"]
    );
    assert_eq!(list_uris(&server.done()), ["cloudreve://my/work"]);
}

#[tokio::test]
async fn visiting_a_child_fetches_only_its_pages_and_remembers_empty_directories() {
    let server = Server::new().await;
    let (directory, id) = setup(&server);
    let branch = file("branch", "branch", true);
    let empty = file("empty", "empty", true);
    enumerate_root(&server, vec![branch.clone(), empty.clone()]);
    enumerate(&directory, &id, ROOT).await.unwrap();

    server.resolve(&branch, &[]);
    let grandchild = nested("deep", "deep", &branch.path, true);
    let leaf = nested("leaf", "leaf.txt", &branch.path, false);
    let mut first = listing(vec![grandchild]);
    first.pagination.page_size = 1;
    first.pagination.total_items = Some(2);
    let mut second = listing(vec![leaf]);
    second.pagination.page = 1;
    second.pagination.page_size = 1;
    second.pagination.total_items = Some(2);
    server.reply("/api/v4/file", first);
    server.reply("/api/v4/file", second);
    let children = enumerate(&directory, &id, "1:branch").await.unwrap();
    assert_eq!(children["items"].as_array().unwrap().len(), 2);
    assert_eq!(
        enumerate(&directory, &id, "1:branch").await.unwrap(),
        children
    );

    server.resolve(&empty, &[]);
    server.reply("/api/v4/file", listing(vec![]));
    assert_eq!(
        enumerate(&directory, &id, "1:empty").await.unwrap()["items"],
        json!([])
    );
    assert_eq!(
        enumerate(&directory, &id, "1:empty").await.unwrap()["items"],
        json!([])
    );
    let state = reopen(&directory, &id).state().unwrap();
    assert!(state.enumerated_directories.contains("1:empty"));
    assert!(!state.enumerated_directories.contains("1:deep"));
    let requests = server.done();
    assert_eq!(
        list_uris(&requests),
        [
            "cloudreve://my/work",
            "cloudreve://my/work/branch",
            "cloudreve://my/work/branch",
            "cloudreve://my/work/empty",
        ]
    );
    assert_eq!(
        requests
            .iter()
            .find(|request| request.query.get("page") == Some(&"1".into()))
            .unwrap()
            .query["uri"],
        branch.path
    );
}

#[tokio::test]
async fn failed_first_population_does_not_mark_a_partial_directory_as_loaded() {
    let server = Server::new().await;
    let (directory, id) = setup(&server);
    let branch = file("branch", "branch", true);
    enumerate_root(&server, vec![branch.clone()]);
    enumerate(&directory, &id, ROOT).await.unwrap();
    let before = reopen(&directory, &id).state().unwrap();
    let child = nested("child", "child.txt", &branch.path, false);
    server.resolve(&branch, &[]);
    let mut page = listing(vec![child.clone()]);
    page.pagination.page_size = 1;
    page.pagination.total_items = Some(2);
    server.reply("/api/v4/file", page);
    server.error("/api/v4/file", 500);
    assert!(enumerate(&directory, &id, "1:branch").await.is_err());
    assert_eq!(reopen(&directory, &id).state().unwrap(), before);

    server.resolve(&branch, &[]);
    server.reply("/api/v4/file", listing(vec![child]));
    assert_eq!(
        enumerate(&directory, &id, "1:branch").await.unwrap()["items"][0]["id"],
        "0:child"
    );
    let after = reopen(&directory, &id).state().unwrap();
    assert!(after.enumerated_directories.contains("1:branch"));
    assert!(
        after
            .changes(WORKING_SET, &before.anchor())
            .unwrap()
            .deleted
            .is_empty()
    );
    server.done();
}

#[tokio::test]
async fn sse_adds_new_folder_entries_but_ignores_their_unvisited_descendants() {
    let server = Server::new().await;
    let (directory, id) = setup(&server);
    enumerate_root(&server, vec![]);
    enumerate(&directory, &id, ROOT).await.unwrap();
    let branch = file("branch", "branch", true);
    server.resolve(&branch, &[]);
    backend::apply_events(
        reopen(&directory, &id),
        vec![notification("branch", "/branch")],
        Arc::default(),
    )
    .await
    .unwrap();
    let anchor = reopen(&directory, &id).state().unwrap().anchor();
    let child = nested("child", "child.txt", &branch.path, false);

    // A precise hint outside populated parents needs no metadata request.
    backend::apply_events(
        reopen(&directory, &id),
        vec![notification("child", "/branch/child.txt")],
        Arc::default(),
    )
    .await
    .unwrap();
    // Hintless events may need identity lookup, but must not import unseen ancestors/children.
    server.resolve(&child, &[]);
    backend::apply_events(
        reopen(&directory, &id),
        vec![notification("child", "")],
        Arc::default(),
    )
    .await
    .unwrap();
    let state = reopen(&directory, &id).state().unwrap();
    assert_eq!(state.anchor(), anchor);
    assert!(!state.items.contains_key("0:child"));
    assert!(!state.enumerated_directories.contains("1:branch"));

    server.resolve(&branch, &[]);
    server.reply("/api/v4/file", listing(vec![child]));
    let children = enumerate(&directory, &id, "1:branch").await.unwrap();
    assert_eq!(children["items"][0]["id"], "0:child");
    assert_eq!(
        list_uris(&server.done()),
        ["cloudreve://my/work", "cloudreve://my/work/branch"]
    );
}

#[tokio::test]
async fn reconnect_relists_only_populated_directories_without_following_new_subtrees() {
    let server = Server::new().await;
    let (directory, id) = setup(&server);
    let branch = file("branch", "branch", true);
    let unseen = file("unseen", "unseen", true);
    let grandchild = nested("deep", "deep", &branch.path, true);
    enumerate_root(&server, vec![branch.clone(), unseen.clone()]);
    enumerate(&directory, &id, ROOT).await.unwrap();
    server.resolve(&branch, &[]);
    server.reply("/api/v4/file", listing(vec![grandchild.clone()]));
    enumerate(&directory, &id, "1:branch").await.unwrap();
    let anchor = reopen(&directory, &id).state().unwrap().anchor();

    let new_root_folder = file("new", "new", true);
    let new_leaf = nested("leaf", "leaf.txt", &branch.path, false);
    server.reply("/api/v4/file/info", file("root", "work", true));
    server.reply("/api/v4/file/info", &branch);
    server.reply("/api/v4/file", listing(vec![grandchild, new_leaf]));
    server.reply(
        "/api/v4/file",
        listing(vec![branch, unseen, new_root_folder]),
    );
    backend::reconcile(reopen(&directory, &id), Arc::default())
        .await
        .unwrap();
    let state = reopen(&directory, &id).state().unwrap();
    assert_eq!(
        state.enumerated_directories,
        std::collections::BTreeSet::from([ROOT.into(), "1:branch".into()])
    );
    let changes = state.changes(WORKING_SET, &anchor).unwrap();
    assert!(changes.items.iter().any(|item| item.id == "0:leaf"));
    assert!(changes.items.iter().any(|item| item.id == "1:new"));
    assert!(changes.deleted.is_empty());
    let requests = server.done();
    assert_eq!(
        &list_uris(&requests)[2..],
        ["cloudreve://my/work/branch", "cloudreve://my/work"]
    );
}

#[tokio::test]
async fn known_local_items_do_not_make_their_parent_directory_fully_populated() {
    let server = Server::new().await;
    let (directory, id) = setup(&server);
    let branch = file("branch", "branch", true);
    enumerate_root(&server, vec![branch.clone()]);
    enumerate(&directory, &id, ROOT).await.unwrap();
    let local = nested("local", "local.txt", &branch.path, false);
    server.resolve(&local, std::slice::from_ref(&branch));
    execute(
        reopen(&directory, &id),
        Operation::Item {
            id: "0:local".into(),
        },
        Arc::default(),
    )
    .await
    .unwrap();
    assert!(
        !reopen(&directory, &id)
            .state()
            .unwrap()
            .enumerated_directories
            .contains("1:branch")
    );

    let mut updated = local.clone();
    updated.primary_entity = Some("v2".into());
    enumerate_root(&server, vec![branch.clone()]);
    server.reply("/api/v4/file/info", &updated);
    server.reply("/api/v4/file/info", &branch);
    backend::reconcile(reopen(&directory, &id), Arc::default())
        .await
        .unwrap();
    assert_eq!(
        reopen(&directory, &id).state().unwrap().items["0:local"].content_version,
        "v2"
    );

    server.resolve(&branch, &[]);
    server.reply(
        "/api/v4/file",
        listing(vec![
            updated,
            nested("sibling", "other.txt", &branch.path, false),
        ]),
    );
    assert_eq!(
        enumerate(&directory, &id, "1:branch").await.unwrap()["items"]
            .as_array()
            .unwrap()
            .len(),
        2
    );
    assert_eq!(
        list_uris(&server.done()),
        [
            "cloudreve://my/work",
            "cloudreve://my/work",
            "cloudreve://my/work/branch"
        ]
    );
}

#[tokio::test]
async fn reconciliation_prunes_deleted_population_markers_without_deleting_moved_children() {
    let server = Server::new().await;
    let (directory, id) = setup(&server);
    let branch = file("branch", "branch", true);
    let child = nested("child", "child.txt", &branch.path, false);
    enumerate_root(&server, vec![branch.clone()]);
    enumerate(&directory, &id, ROOT).await.unwrap();
    server.resolve(&branch, &[]);
    server.reply("/api/v4/file", listing(vec![child]));
    enumerate(&directory, &id, "1:branch").await.unwrap();
    let anchor = reopen(&directory, &id).state().unwrap().anchor();

    let target = file("target", "target", true);
    let moved = nested("child", "child.txt", &target.path, false);
    server.reply("/api/v4/file/info", file("root", "work", true));
    server.error("/api/v4/file/info", 404);
    server.reply("/api/v4/file", listing(vec![target.clone()]));
    server.reply("/api/v4/file/info", &moved);
    server.reply("/api/v4/file/info", &target);
    backend::reconcile(reopen(&directory, &id), Arc::default())
        .await
        .unwrap();
    let state = reopen(&directory, &id).state().unwrap();
    assert_eq!(
        state.enumerated_directories,
        std::collections::BTreeSet::from([ROOT.into()])
    );
    assert_eq!(state.items["0:child"].parent_id, "1:target");
    assert_eq!(
        state.changes(WORKING_SET, &anchor).unwrap().deleted,
        ["1:branch"]
    );
    assert!(!list_uris(&server.done()).contains(&target.path.as_str()));
}

#[tokio::test]
async fn legacy_snapshots_preserve_known_items_without_assuming_every_folder_was_visited() {
    let server = Server::new().await;
    let (directory, id) = setup(&server);
    let store = reopen(&directory, &id);
    let branch = file("branch", "branch", true);
    let child = nested("child", "child.txt", &branch.path, false);
    seed(&store, &branch);
    let mut state = store.state().unwrap();
    state.initialized = true;
    state.upsert(Item::from_remote(&child, "1:branch".into(), false).unwrap());
    let mut legacy = serde_json::to_value(&state).unwrap();
    legacy
        .as_object_mut()
        .unwrap()
        .remove("enumerated_directories");
    crate::store::atomic_write(&store.directory.join("state.json"), &legacy).unwrap();
    assert!(store.state().unwrap().enumerated_directories.is_empty());
    let anchor = state.anchor();
    drop(store);

    server.reply("/api/v4/file/info", file("root", "work", true));
    server.reply("/api/v4/file/info", &child);
    server.reply("/api/v4/file/info", &branch);
    server.reply("/api/v4/file/info", &branch);
    backend::reconcile(reopen(&directory, &id), Arc::default())
        .await
        .unwrap();
    let current = reopen(&directory, &id).state().unwrap();
    assert_eq!(current.items, state.items);
    assert!(
        current
            .changes(WORKING_SET, &anchor)
            .unwrap()
            .deleted
            .is_empty()
    );
    assert!(current.enumerated_directories.is_empty());
    assert!(list_uris(&server.done()).is_empty());
}

#[tokio::test]
async fn relative_sse_move_paths_preserve_literal_filename_characters_and_loaded_scope() {
    let server = Server::new().await;
    let (directory, id) = setup(&server);
    let folder = nested("special", "special # %", "cloudreve://my/work", true);
    enumerate_root(&server, vec![folder.clone()]);
    enumerate(&directory, &id, ROOT).await.unwrap();
    server.resolve(&folder, &[]);
    server.reply("/api/v4/file", listing(vec![]));
    enumerate(&directory, &id, "1:special").await.unwrap();

    let child = nested("child", "file?%.txt", &folder.path, false);
    server.resolve(&child, std::slice::from_ref(&folder));
    backend::apply_events(
        reopen(&directory, &id),
        vec![FileEventData {
            event_type: FileEventType::Rename,
            file_id: "child".into(),
            from: "/unvisited/file?%.txt".into(),
            to: "/special # %/file?%.txt".into(),
        }],
        Arc::default(),
    )
    .await
    .unwrap();
    let state = reopen(&directory, &id).state().unwrap();
    assert_eq!(state.items["0:child"].uri, child.path);
    assert_eq!(state.items["0:child"].parent_id, "1:special");
    let requests = server.done();
    assert_eq!(list_uris(&requests).len(), 2);
}
