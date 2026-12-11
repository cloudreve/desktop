use super::*;
use crate::{
    backend,
    watcher::{self, Role},
};
use cloudreve_api::models::explorer::{FileEventData, FileEventType};
use std::time::Duration;

async fn notified(receiver: &mut tokio::sync::mpsc::UnboundedReceiver<()>) {
    tokio::time::timeout(Duration::from_secs(10), receiver.recv())
        .await
        .unwrap()
        .unwrap();
}

#[tokio::test]
async fn a_root_move_discovered_elsewhere_reconnects_on_the_next_heartbeat_without_polling_the_server() {
    let server = Server::new().await;
    let temporary = tempfile::tempdir().unwrap();
    let store = store(temporary.path(), &server.origin);
    let domain = store.config().unwrap().id;
    seed(&store, &file("a", "a.txt", false));
    drop(store);
    let sender = server.stream();
    baseline(&server, vec![file("a", "a.txt", false)]);
    let (signal, mut signals) = tokio::sync::mpsc::unbounded_channel();
    let root = temporary.path().to_path_buf();
    let id = domain.clone();
    let task = tokio::spawn(async move {
        watcher::watch_connection(&root, &id, "watcher", Arc::default(), &|| {
            signal.send(()).unwrap();
            async { Ok(true) }
        }).await
    });
    notified(&mut signals).await;
    let request_count = server.state.requests.lock().unwrap().len();
    let store = DomainStore::open(temporary.path(), &domain, &CancellationToken::new()).unwrap();
    let mut state = store.state().unwrap();
    state.items.get_mut(ROOT).unwrap().uri = "cloudreve://my/moved".into();
    state.items.get_mut("0:a").unwrap().uri = "cloudreve://my/moved/a.txt".into();
    store.save_state(&state).unwrap();
    drop(store);
    sender.send(b"event:keep-alive\ndata:<nil>\n\n".to_vec()).unwrap();
    tokio::time::timeout(Duration::from_secs(5), task).await.unwrap().unwrap().unwrap();
    assert_eq!(server.done().len(), request_count);
}

fn event(sender: &tokio::sync::mpsc::UnboundedSender<Vec<u8>>, id: &str, kind: FileEventType) {
    let data = serde_json::to_string(&vec![FileEventData {
        event_type: kind,
        file_id: id.into(),
        from: "cloudreve://my/work/a.txt".into(),
        to: String::new(),
    }])
    .unwrap();
    sender
        .send(format!("event:event\ndata:{data}\n\n").into_bytes())
        .unwrap();
}

fn baseline(server: &Server, files: Vec<FileResponse>) {
    server.reply("/api/v4/file/info", file("root", "work", true));
    server.reply("/api/v4/file", listing(files));
}

#[tokio::test]
async fn sse_updates_and_deletes_are_durable_before_signalling_and_enumeration_is_cached() {
    let server = Server::new().await;
    let temporary = tempfile::tempdir().unwrap();
    let store = store(temporary.path(), &server.origin);
    let domain = store.config().unwrap().id;
    let (anchor, _) = seed(&store, &file("a", "a.txt", false));
    drop(store);
    let sender = server.stream();
    baseline(&server, vec![file("a", "a.txt", false)]);
    let (signal, mut signals) = tokio::sync::mpsc::unbounded_channel();
    let root = temporary.path().to_path_buf();
    let id = domain.clone();
    let task = tokio::spawn(async move {
        watcher::watch_connection(&root, &id, "watcher", Arc::default(), &|| {
            signal.send(()).unwrap();
            async { Ok(true) }
        })
        .await
    });
    notified(&mut signals).await;

    let mut newer = file("a", "a.txt", false);
    newer.primary_entity = Some("v2".into());
    server.resolve(&newer, &[]);
    event(&sender, "a", FileEventType::Modify);
    notified(&mut signals).await;
    let store = DomainStore::open(temporary.path(), &domain, &CancellationToken::new()).unwrap();
    assert_eq!(store.state().unwrap().items["0:a"].content_version, "v2");
    let changes = execute(
        store,
        Operation::Changes {
            container: WORKING_SET.into(),
            anchor,
        },
        Arc::default(),
    )
    .await
    .unwrap();
    assert_eq!(changes["items"][0]["content_version"], "v2");
    let next_anchor = changes["anchor"].as_str().unwrap().to_string();

    server.reply("/api/v4/file/info", file("root", "work", true));
    server.error("/api/v4/file/info", 404);
    event(&sender, "a", FileEventType::Delete);
    notified(&mut signals).await;
    let store = DomainStore::open(temporary.path(), &domain, &CancellationToken::new()).unwrap();
    let changes = execute(
        store,
        Operation::Changes {
            container: WORKING_SET.into(),
            anchor: next_anchor,
        },
        Arc::default(),
    )
    .await
    .unwrap();
    assert_eq!(changes["deleted"], json!(["0:a"]));
    task.abort();
    let _ = task.await;
    let requests = server.done();
    assert_eq!(
        requests
            .iter()
            .filter(|request| request.path == "/api/v4/file")
            .count(),
        1
    );
}

#[tokio::test]
async fn reconnect_reconciles_changes_missed_while_disconnected() {
    let server = Server::new().await;
    let temporary = tempfile::tempdir().unwrap();
    let store = store(temporary.path(), &server.origin);
    let domain = store.config().unwrap().id;
    let (anchor, _) = seed(&store, &file("a", "a.txt", false));
    drop(store);
    for pass in 0..2 {
        let sender = server.stream();
        let mut current = file("a", "a.txt", false);
        if pass == 1 {
            current.primary_entity = Some("v2".into());
        }
        baseline(&server, vec![current]);
        let (signal, mut signals) = tokio::sync::mpsc::unbounded_channel();
        let root = temporary.path().to_path_buf();
        let id = domain.clone();
        let task = tokio::spawn(async move {
            watcher::watch_connection(&root, &id, "watcher", Arc::default(), &|| {
                signal.send(()).unwrap();
                async { Ok(true) }
            })
            .await
        });
        notified(&mut signals).await;
        drop(sender);
        assert!(
            tokio::time::timeout(Duration::from_secs(5), task)
                .await
                .unwrap()
                .unwrap()
                .is_err()
        );
    }
    let store = DomainStore::open(temporary.path(), &domain, &CancellationToken::new()).unwrap();
    let changes = store
        .state()
        .unwrap()
        .changes(WORKING_SET, &anchor)
        .unwrap();
    assert_eq!(changes.items[0].content_version, "v2");
    server.done();
}

#[tokio::test]
async fn tray_listener_takes_over_and_extension_resumes_after_tray_exit() {
    let server = Server::new().await;
    let temporary = tempfile::tempdir().unwrap();
    let store = store(temporary.path(), &server.origin);
    let domain = store.config().unwrap().id;
    seed(&store, &file("a", "a.txt", false));
    drop(store);
    let extension_control = Arc::<OperationControl>::default();
    let host_control = Arc::<OperationControl>::default();
    let (signal, mut signals) = tokio::sync::mpsc::unbounded_channel();
    let mut tasks = Vec::new();
    let mut streams = Vec::new();
    for role in [Role::Extension, Role::Host] {
        streams.push(server.stream());
        baseline(&server, vec![file("a", "a.txt", false)]);
        let signal = signal.clone();
        tasks.push(tokio::spawn(watcher::run(
            temporary.path().to_path_buf(),
            domain.clone(),
            role,
            if role == Role::Host {
                host_control.clone()
            } else {
                extension_control.clone()
            },
            Arc::default(),
            move || {
                signal.send(()).unwrap();
                async { Ok(true) }
            },
        )));
        notified(&mut signals).await;
    }
    // Let the extension observe ownership before stopping the host.
    tokio::time::sleep(Duration::from_millis(2200)).await;
    streams.push(server.stream());
    baseline(&server, vec![file("a", "a.txt", false)]);
    host_control.cancel.cancel();
    notified(&mut signals).await;
    extension_control.cancel.cancel();
    for task in tasks {
        tokio::time::timeout(Duration::from_secs(5), task)
            .await
            .unwrap()
            .unwrap();
    }
    let requests = server.done();
    assert_eq!(
        requests
            .iter()
            .filter(|request| request.path == "/api/v4/file/events")
            .count(),
        3
    );
}

#[tokio::test]
async fn failed_incremental_batch_does_not_publish_partial_tombstones() {
    let server = Server::new().await;
    let temporary = tempfile::tempdir().unwrap();
    let store = store(temporary.path(), &server.origin);
    seed(&store, &file("a", "a.txt", false));
    let mut state = store.state().unwrap();
    state.initialized = true;
    state.upsert(Item::from_remote(&file("b", "b.txt", false), ROOT.into(), false).unwrap());
    store.save_state(&state).unwrap();
    let path = store.directory.join("state.json");
    let original = std::fs::read(&path).unwrap();
    server.reply("/api/v4/file/info", file("root", "work", true));
    server.error("/api/v4/file/info", 404);
    server.error("/api/v4/file/info", 500);
    let events = ["a", "b"]
        .into_iter()
        .map(|id| FileEventData {
            event_type: FileEventType::Delete,
            file_id: id.into(),
            from: String::new(),
            to: String::new(),
        })
        .collect();
    assert!(
        backend::apply_events(store, events, Arc::default())
            .await
            .is_err()
    );
    assert_eq!(std::fs::read(path).unwrap(), original);
    server.done();
}

#[tokio::test]
async fn moved_folder_rewrites_cached_descendants_without_scanning_the_tree() {
    let server = Server::new().await;
    let temporary = tempfile::tempdir().unwrap();
    for metadata_lookup_first in [false, true] {
        let store = store(temporary.path(), &server.origin);
        let id = store.config().unwrap().id;
        let folder = file("folder", "folder", true);
        seed(&store, &folder);
        let mut child = file("child", "child.txt", false);
        child.path = "cloudreve://my/work/folder/child.txt".into();
        let mut state = store.state().unwrap();
        state.initialized = true;
        state.upsert(Item::from_remote(&child, "1:folder".into(), false).unwrap());
        state.enumerated_directories.insert("1:folder".into());
        store.save_state(&state).unwrap();
        drop(store);

        let renamed = file("folder", "renamed", true);
        if metadata_lookup_first {
            server.resolve(&renamed, &[]);
            let store =
                DomainStore::open(temporary.path(), &id, &CancellationToken::new()).unwrap();
            execute(
                store,
                Operation::Item {
                    id: "1:folder".into(),
                },
                Arc::default(),
            )
            .await
            .unwrap();
        }
        server.resolve(&renamed, &[]);
        let store = DomainStore::open(temporary.path(), &id, &CancellationToken::new()).unwrap();
        backend::apply_events(
            store,
            vec![FileEventData {
                file_id: "folder".into(),
                event_type: FileEventType::Rename,
                from: folder.path,
                to: renamed.path,
            }],
            Arc::default(),
        )
        .await
        .unwrap();
        let store = DomainStore::open(temporary.path(), &id, &CancellationToken::new()).unwrap();
        assert_eq!(
            store.state().unwrap().items["0:child"].uri,
            "cloudreve://my/work/renamed/child.txt"
        );
        assert!(
            store
                .state()
                .unwrap()
                .enumerated_directories
                .contains("1:folder")
        );
    }
    assert!(
        server
            .done()
            .iter()
            .all(|request| request.path == "/api/v4/file/info")
    );
}

#[tokio::test]
async fn deleting_parent_preserves_children_that_were_moved_out() {
    let server = Server::new().await;
    let temporary = tempfile::tempdir().unwrap();
    let store = store(temporary.path(), &server.origin);
    let domain = store.config().unwrap().id;
    seed(&store, &file("folder", "folder", true));
    let mut child = file("child", "child.txt", false);
    child.path = "cloudreve://my/work/folder/child.txt".into();
    let mut state = store.state().unwrap();
    state.initialized = true;
    state.upsert(Item::from_remote(&child, "1:folder".into(), false).unwrap());
    store.save_state(&state).unwrap();
    let anchor = state.anchor();
    server.reply("/api/v4/file/info", file("root", "work", true));
    server.error("/api/v4/file/info", 404);
    server.reply("/api/v4/file/info", file("child", "child.txt", false));
    backend::apply_events(
        store,
        vec![FileEventData {
            file_id: "folder".into(),
            event_type: FileEventType::Delete,
            from: String::new(),
            to: String::new(),
        }],
        Arc::default(),
    )
    .await
    .unwrap();
    let store = DomainStore::open(temporary.path(), &domain, &CancellationToken::new()).unwrap();
    let state = store.state().unwrap();
    assert_eq!(state.items["0:child"].parent_id, ROOT);
    assert_eq!(
        state.changes(WORKING_SET, &anchor).unwrap().deleted,
        ["1:folder"]
    );
    server.done();
}

#[tokio::test]
async fn reconnect_resolves_a_moved_sync_root_instead_of_retrying_the_obsolete_path() {
    let server = Server::new().await;
    let temporary = tempfile::tempdir().unwrap();
    let store = store(temporary.path(), &server.origin);
    let domain = store.config().unwrap().id;
    seed(&store, &file("a", "a.txt", false));
    drop(store);
    let sender = server.stream();
    let mut moved_root = file("root", "moved", true);
    moved_root.path = "cloudreve://my/moved".into();
    let mut child = file("a", "a.txt", false);
    child.path = "cloudreve://my/moved/a.txt".into();
    server.error("/api/v4/file/events", 404);
    server.reply("/api/v4/file/info", &moved_root);
    server.reply("/api/v4/file/info", &moved_root);
    server.reply("/api/v4/file", listing(vec![child]));
    let (signal, mut signals) = tokio::sync::mpsc::unbounded_channel();
    let root = temporary.path().to_path_buf();
    let id = domain.clone();
    let task = tokio::spawn(async move {
        watcher::watch_connection(&root, &id, "watcher", Arc::default(), &|| {
            signal.send(()).unwrap();
            async { Ok(true) }
        })
        .await
    });
    notified(&mut signals).await;
    let store = DomainStore::open(temporary.path(), &domain, &CancellationToken::new()).unwrap();
    assert_eq!(
        store.state().unwrap().items[ROOT].uri,
        "cloudreve://my/moved"
    );
    drop(store);
    drop(sender);
    assert!(
        tokio::time::timeout(Duration::from_secs(5), task)
            .await
            .unwrap()
            .unwrap()
            .is_err()
    );
    let requests = server.done();
    let subscriptions: Vec<_> = requests
        .iter()
        .filter(|request| request.path == "/api/v4/file/events")
        .collect();
    assert_eq!(subscriptions.len(), 2);
    assert_eq!(subscriptions[1].query["uri"], "cloudreve://my/moved");
}

#[tokio::test]
async fn untyped_deleted_id_does_not_break_the_stream_or_lose_the_next_creation() {
    let server = Server::new().await;
    let temporary = tempfile::tempdir().unwrap();
    let store = store(temporary.path(), &server.origin);
    let domain = store.config().unwrap().id;
    seed(&store, &file("a", "a.txt", false));
    drop(store);
    let sender = server.stream();
    baseline(&server, vec![file("a", "a.txt", false)]);
    let (signal, mut signals) = tokio::sync::mpsc::unbounded_channel();
    let root = temporary.path().to_path_buf();
    let id = domain.clone();
    let task = tokio::spawn(async move {
        watcher::watch_connection(&root, &id, "watcher", Arc::default(), &|| {
            signal.send(()).unwrap();
            async { Ok(true) }
        })
        .await
    });
    notified(&mut signals).await;

    server.reply("/api/v4/file/info", file("root", "work", true));
    server.error("/api/v4/file/info", -1);
    server.reply("/api/v4/file", listing(vec![]));
    event(&sender, "a", FileEventType::Delete);
    notified(&mut signals).await;
    let store = DomainStore::open(temporary.path(), &domain, &CancellationToken::new()).unwrap();
    assert!(!store.state().unwrap().items.contains_key("0:a"));
    drop(store);

    server.resolve(&file("b", "b.txt", false), &[]);
    event(&sender, "b", FileEventType::Create);
    notified(&mut signals).await;
    let store = DomainStore::open(temporary.path(), &domain, &CancellationToken::new()).unwrap();
    assert!(store.state().unwrap().items.contains_key("0:b"));
    assert!(!store.state().unwrap().needs_reconcile);
    drop(store);
    task.abort();
    let _ = task.await;
    assert_eq!(
        server
            .done()
            .iter()
            .filter(|request| request.path == "/api/v4/file/events")
            .count(),
        1
    );
}

#[tokio::test]
async fn deleted_directory_and_children_with_untyped_errors_use_confirmed_ancestor_absence() {
    let server = Server::new().await;
    let temporary = tempfile::tempdir().unwrap();
    let store = store(temporary.path(), &server.origin);
    let domain = store.config().unwrap().id;
    seed(&store, &file("folder", "folder", true));
    let mut state = store.state().unwrap();
    state.initialized = true;
    let mut child = file("child", "child.txt", false);
    child.path = "cloudreve://my/work/folder/child.txt".into();
    state.upsert(Item::from_remote(&child, "1:folder".into(), false).unwrap());
    state.enumerated_directories.insert("1:folder".into());
    store.save_state(&state).unwrap();
    let anchor = state.anchor();
    server.reply("/api/v4/file/info", file("root", "work", true));
    server.error("/api/v4/file/info", -1);
    server.reply("/api/v4/file", listing(vec![]));
    server.error("/api/v4/file/info", -1);
    server.error("/api/v4/file", -1);
    backend::apply_events(
        store,
        vec![FileEventData {
            event_type: FileEventType::Delete,
            file_id: "folder".into(),
            from: "/folder".into(),
            to: String::new(),
        }],
        Arc::default(),
    )
    .await
    .unwrap();
    let store = DomainStore::open(temporary.path(), &domain, &CancellationToken::new()).unwrap();
    let state = store.state().unwrap();
    assert_eq!(
        state.changes(WORKING_SET, &anchor).unwrap().deleted,
        ["0:child", "1:folder"]
    );
    assert!(!state.enumerated_directories.contains("1:folder"));
    server.done();
}

#[tokio::test]
async fn deletion_of_an_unknown_item_needs_no_lookup_and_does_not_interrupt_sync() {
    let server = Server::new().await;
    let temporary = tempfile::tempdir().unwrap();
    let store = store(temporary.path(), &server.origin);
    seed(&store, &file("a", "a.txt", false));
    let mut state = store.state().unwrap();
    state.initialized = true;
    store.save_state(&state).unwrap();
    let path = store.directory.join("state.json");
    let original = std::fs::read(&path).unwrap();
    backend::apply_events(
        store,
        vec![FileEventData {
            event_type: FileEventType::Delete,
            file_id: "unknown".into(),
            from: "/unknown.txt".into(),
            to: String::new(),
        }],
        Arc::default(),
    )
    .await
    .unwrap();
    assert_eq!(std::fs::read(path).unwrap(), original);
    assert!(server.done().is_empty());
}
