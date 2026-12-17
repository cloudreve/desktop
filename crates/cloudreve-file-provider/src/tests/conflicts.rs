use super::*;
use crate::model::{ConflictChoice, ConflictRecord};

fn reopen(root: &std::path::Path, domain: &str) -> DomainStore {
    DomainStore::open(root, domain, &CancellationToken::new()).unwrap()
}

fn modify(base: &Item, contents: &std::path::Path) -> Operation {
    Operation::Modify {
        id: base.id.clone(),
        content_version: base.content_version.clone(),
        metadata_version: base.metadata_version.clone(),
        name: None,
        parent: None,
        contents: Some(contents.into()),
    }
}

async fn conflict(
    server: &Server,
    root: &std::path::Path,
) -> (String, Item, FileResponse, PathBuf, ConflictRecord) {
    let store = store(root, &server.origin);
    let domain = store.config().unwrap().id;
    let (_, base) = seed(&store, &file("a", "a.txt", false));
    let contents = root.join(format!("local-{domain}"));
    std::fs::write(&contents, b"edit").unwrap();
    let mut remote = file("a", "a.txt", false);
    remote.primary_entity = Some("v2".into());
    server.resolve(&remote, &[]);
    let error = execute(store, modify(&base, &contents), Arc::default())
        .await
        .unwrap_err();
    assert_eq!(ProviderError::from_error(&error).code, "conflict");
    let state = reopen(root, &domain).state().unwrap();
    let record = state.conflicts[&base.id].clone();
    assert_eq!(
        state.items[&base.id].conflict_id.as_deref(),
        Some(record.id.as_str())
    );
    assert_eq!(
        std::fs::read(
            root.join(&domain)
                .join("conflicts")
                .join(format!("{}.data", record.id))
        )
        .unwrap(),
        b"edit"
    );
    (domain, base, remote, contents, record)
}

async fn choose(
    root: &std::path::Path,
    domain: &str,
    base: &Item,
    record: &ConflictRecord,
    choice: ConflictChoice,
) {
    execute(
        reopen(root, domain),
        Operation::ChooseConflict {
            id: base.id.clone(),
            conflict_id: record.id.clone(),
            choice,
        },
        Arc::default(),
    )
    .await
    .unwrap();
}

fn upload(server: &Server) {
    server.reply(
        "/api/v4/file/upload",
        UploadCredential {
            session_id: "session".into(),
            expires: 9_999_999_999,
            chunk_size: 4,
            ..Default::default()
        },
    );
    server.reply("/api/v4/file/upload/session/0", Value::Null);
}
use cloudreve_api::models::explorer::UploadCredential;

#[tokio::test]
async fn folder_metadata_refreshes_are_not_content_conflicts_and_real_stale_renames_remain_errors() {
    let server = Server::new().await;
    let root = tempfile::tempdir().unwrap();
    let store = store(root.path(), &server.origin);
    let domain = store.config().unwrap().id;
    let remote = file("folder", "folder", true);
    let (_, base) = seed(&store, &remote);
    let mut changed = remote.clone();
    changed.updated_at = "2026-02-01T00:00:00Z".into();
    server.resolve(&changed, &[]);
    let no_change = Operation::Modify {
        id: base.id.clone(), content_version: base.content_version.clone(), metadata_version: base.metadata_version.clone(),
        name: Some(base.name.clone()), parent: Some(base.parent_id.clone()), contents: None,
    };
    execute(store, no_change, Arc::default()).await.unwrap();
    let store = reopen(root.path(), &domain);
    assert!(store.state().unwrap().conflicts.is_empty());
    server.resolve(&changed, &[]);
    let stale_rename = Operation::Modify {
        id: base.id, content_version: base.content_version, metadata_version: base.metadata_version,
        name: Some("new-name".into()), parent: None, contents: None,
    };
    let error = execute(store, stale_rename, Arc::default()).await.unwrap_err();
    assert_eq!(ProviderError::from_error(&error).code, "metadata_changed");
    assert!(server.done().iter().all(|request| request.path == "/api/v4/file/info"));
}

#[tokio::test]
async fn native_uuid_requests_publish_completed_transfer_history_through_the_real_ffi() {
    use std::ffi::{CStr, CString};
    let server = Server::new().await;
    let root = tempfile::tempdir().unwrap();
    let store = store(root.path(), &server.origin);
    let domain = store.config().unwrap().id;
    let remote = file("a", "a.txt", false);
    seed(&store, &remote);
    drop(store);
    server.reply("/api/v4/file/info", &remote);
    server.reply(
        "/api/v4/file/url",
        json!({
            "urls": [{"url": format!("{}/content", server.origin)}], "expires": "",
        }),
    );
    server.state.replies.lock().unwrap().push_back(Reply {
        path: "/content",
        body: Value::Null,
        raw: Some(b"data".to_vec()),
        action: None,
    });
    let request_id = uuid::Uuid::new_v4().to_string().to_uppercase();
    let destination = root.path().join("download");
    let input = CString::new(
        json!({
            "request_id": request_id, "domain_id": domain, "storage_path": root.path(),
            "operation": {"kind":"fetch", "id":"0:a", "version":"v1", "destination":destination},
        })
        .to_string(),
    )
    .unwrap();
    let value = tokio::task::spawn_blocking(move || unsafe {
        let id = CString::new(request_id).unwrap();
        assert!(crate::ffi::crfp_begin(id.as_ptr()));
        let response = crate::ffi::crfp_call(input.as_ptr());
        let value: Value = serde_json::from_slice(CStr::from_ptr(response).to_bytes()).unwrap();
        crate::ffi::crfp_free(response);
        crate::ffi::crfp_end(id.as_ptr());
        value
    })
    .await
    .unwrap();
    assert!(value.get("error").is_none(), "{value}");
    assert_eq!(std::fs::read(destination).unwrap(), b"data");
    let (active, history) = crate::activity::recent(&root.path().join(domain)).unwrap();
    assert!(active.is_empty());
    assert_eq!(history.len(), 1);
    assert_eq!(
        history[0].status,
        cloudreve_sync::inventory::TaskStatus::Completed
    );
    assert_eq!(history[0].processed_bytes, 4);
    assert_eq!(history[0].task_type, "download");
    server.done();
}

#[tokio::test]
async fn file_creation_from_a_small_native_callback_stack_completes_the_upload() {
    use std::ffi::{CStr, CString};
    let server = Server::new().await;
    let root = tempfile::tempdir().unwrap();
    let store = store(root.path(), &server.origin);
    let mut config = store.config().unwrap();
    config.remote_path = "cloudreve://my".into();
    store.save_config(&config).unwrap();
    drop(store);
    let contents = root.path().join("new-file");
    std::fs::write(&contents, b"data").unwrap();
    let mut parent = file("root", "", true);
    parent.path = "cloudreve://my".into();
    server.reply(
        "/api/v4/file",
        ListResponse {
            parent: Some(parent),
            ..Default::default()
        },
    );
    upload(&server);
    let mut created = file("new", "new.txt", false);
    created.path = "cloudreve://my/new.txt".into();
    server.reply("/api/v4/file/info", &created);
    let request_id = uuid::Uuid::new_v4().to_string().to_uppercase();
    let input = CString::new(
        json!({
            "request_id": request_id, "domain_id": config.id, "storage_path": root.path(),
            "operation": {"kind":"create", "request_id":"new-local-item", "parent":"root",
                          "name":"new.txt", "folder":false, "contents":contents},
        })
        .to_string(),
    )
    .unwrap();
    let value = tokio::task::spawn_blocking(move || {
        std::thread::Builder::new()
            .stack_size(512 * 1024)
            .spawn(move || unsafe {
                let id = CString::new(request_id).unwrap();
                assert!(crate::ffi::crfp_begin(id.as_ptr()));
                let response = crate::ffi::crfp_call(input.as_ptr());
                let value: Value =
                    serde_json::from_slice(CStr::from_ptr(response).to_bytes()).unwrap();
                crate::ffi::crfp_free(response);
                crate::ffi::crfp_end(id.as_ptr());
                value
            })
            .unwrap()
            .join()
            .unwrap()
    })
    .await
    .unwrap();
    assert_eq!(value["value"]["id"], "0:new", "{value}");
    let (_, history) = crate::activity::recent(&root.path().join(config.id)).unwrap();
    assert_eq!(
        history[0].status,
        cloudreve_sync::inventory::TaskStatus::Completed
    );
    server.done();
}

#[tokio::test]
async fn keep_remote_returns_remote_version_without_mutations_and_replays_after_restart() {
    let server = Server::new().await;
    let root = tempfile::tempdir().unwrap();
    let (domain, base, remote, contents, record) = conflict(&server, root.path()).await;
    choose(
        root.path(),
        &domain,
        &base,
        &record,
        ConflictChoice::KeepRemote,
    )
    .await;
    for _ in 0..2 {
        server.resolve(&remote, &[]);
        let result = execute(
            reopen(root.path(), &domain),
            modify(&base, &contents),
            Arc::default(),
        )
        .await
        .unwrap();
        assert_eq!(result["content_version"], "v2");
        assert!(result["conflict_id"].is_null());
    }
    assert!(
        reopen(root.path(), &domain).state().unwrap().conflicts[&base.id]
            .resolved
            .is_some()
    );
    assert_eq!(std::fs::read(contents).unwrap(), b"edit"); // Finder, not the backend, applies the returned version.
    assert!(
        server
            .done()
            .iter()
            .all(|request| request.path == "/api/v4/file/info")
    );
}

#[tokio::test]
async fn scoped_manual_sync_updates_metadata_without_retrying_an_unresolved_content_conflict() {
    let server = Server::new().await;
    let root = tempfile::tempdir().unwrap();
    let (domain, base, remote, _, record) = conflict(&server, root.path()).await;
    server.resolve(&remote, &[]);
    let result = execute(reopen(root.path(), &domain), Operation::SyncItems {
        ids: vec![base.id.clone()], parents: false,
    }, Arc::default()).await.unwrap();
    assert_eq!(result["retry_ids"], json!([]));
    assert!(!result["domain_wide"].as_bool().unwrap());
    assert_eq!(reopen(root.path(), &domain).state().unwrap().conflicts[&base.id], record);
    server.done();
}

#[tokio::test]
async fn a_decision_never_discards_new_local_edits_or_overwrites_a_newer_remote_version() {
    let server = Server::new().await;
    let root = tempfile::tempdir().unwrap();
    for local_change in [true, false] {
        let (domain, base, mut remote, contents, record) = conflict(&server, root.path()).await;
        choose(
            root.path(),
            &domain,
            &base,
            &record,
            ConflictChoice::OverwriteRemote,
        )
        .await;
        if local_change {
            std::fs::write(&contents, b"new edit").unwrap();
        } else {
            remote.primary_entity = Some("v3".into());
        }
        server.resolve(&remote, &[]);
        let error = execute(
            reopen(root.path(), &domain),
            modify(&base, &contents),
            Arc::default(),
        )
        .await
        .unwrap_err();
        assert_eq!(ProviderError::from_error(&error).code, "conflict");
        let state = reopen(root.path(), &domain).state().unwrap();
        assert_ne!(state.conflicts[&base.id].id, record.id);
        assert!(state.conflicts[&base.id].choice.is_none());
        let stale = execute(
            reopen(root.path(), &domain),
            Operation::ChooseConflict {
                id: base.id,
                conflict_id: record.id,
                choice: ConflictChoice::KeepRemote,
            },
            Arc::default(),
        )
        .await;
        assert!(stale.is_err());
    }
    assert!(
        server
            .done()
            .iter()
            .all(|request| request.path == "/api/v4/file/info")
    );
}

#[tokio::test]
async fn overwrite_is_conditioned_on_the_reviewed_remote_version_and_does_not_repeat_the_upload() {
    let server = Server::new().await;
    let root = tempfile::tempdir().unwrap();
    let (domain, base, remote, contents, record) = conflict(&server, root.path()).await;
    choose(
        root.path(),
        &domain,
        &base,
        &record,
        ConflictChoice::OverwriteRemote,
    )
    .await;
    server.resolve(&remote, &[]);
    upload(&server);
    let mut updated = remote.clone();
    updated.primary_entity = Some("v3".into());
    server.resolve(&updated, &[]);
    let result = execute(
        reopen(root.path(), &domain),
        modify(&base, &contents),
        Arc::default(),
    )
    .await
    .unwrap();
    assert_eq!(result["content_version"], "v3");
    server.resolve(&updated, &[]);
    execute(
        reopen(root.path(), &domain),
        modify(&base, &contents),
        Arc::default(),
    )
    .await
    .unwrap();
    let requests = server.done();
    let uploads: Vec<_> = requests
        .iter()
        .filter(|request| request.path == "/api/v4/file/upload")
        .collect();
    assert_eq!(uploads.len(), 1);
    assert_eq!(uploads[0].body["previous"], "v2");
}

#[tokio::test]
async fn keep_both_creates_a_separate_identity_and_returns_the_original_remote_version() {
    let server = Server::new().await;
    let root = tempfile::tempdir().unwrap();
    let (domain, base, remote, contents, record) = conflict(&server, root.path()).await;
    choose(
        root.path(),
        &domain,
        &base,
        &record,
        ConflictChoice::SaveAsNew,
    )
    .await;
    server.resolve(&remote, &[]);
    server.reply("/api/v4/file/info", file("root", "work", true));
    upload(&server);
    let name = format!("a (conflict {}).txt", &record.id[..8]);
    let copy = file("copy", &name, false);
    server.reply("/api/v4/file/info", &copy);
    server.resolve(&remote, &[]);
    let result = execute(
        reopen(root.path(), &domain),
        modify(&base, &contents),
        Arc::default(),
    )
    .await
    .unwrap();
    assert_eq!(result["id"], "0:a");
    assert_eq!(result["content_version"], "v2");
    let state = reopen(root.path(), &domain).state().unwrap();
    assert!(state.items.contains_key("0:copy"));
    assert!(state.items["0:a"].conflict_id.is_none());
    server.resolve(&remote, &[]);
    let replay = execute(
        reopen(root.path(), &domain),
        modify(&base, &contents),
        Arc::default(),
    )
    .await
    .unwrap();
    assert_eq!(replay["resolution"], "save_as_new");
    let requests = server.done();
    assert_eq!(
        requests
            .iter()
            .filter(|request| request.path == "/api/v4/file/upload")
            .count(),
        1
    );
    let create = requests
        .iter()
        .find(|request| request.path == "/api/v4/file/upload")
        .unwrap();
    assert!(create.body.get("previous").is_none());
    assert!(create.body["uri"].as_str().unwrap().contains("conflict"));
}
