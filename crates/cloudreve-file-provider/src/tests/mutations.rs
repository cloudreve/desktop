use super::*;
use crate::model::{MutationPhase, MutationRecord, MutationStep};

fn changed(id: &str, name: &str, timestamp: &str) -> FileResponse {
    let mut file = file(id, name, false);
    file.updated_at = timestamp.into();
    file
}

fn modification(base: &Item, name: &str, contents: Option<PathBuf>) -> Operation {
    Operation::Modify {
        id: base.id.clone(),
        content_version: base.content_version.clone(),
        metadata_version: base.metadata_version.clone(),
        name: Some(name.into()),
        parent: None,
        contents,
    }
}

fn reopened(root: &std::path::Path, domain: &str) -> DomainStore {
    DomainStore::open(root, domain, &CancellationToken::new()).unwrap()
}

#[tokio::test]
async fn failed_upload_undoes_rename_and_retry_accepts_the_compensated_base_version() {
    let server = Server::new().await;
    let temporary = tempfile::tempdir().unwrap();
    let store = store(temporary.path(), &server.origin);
    let domain = store.config().unwrap().id;
    let original = file("a", "a.txt", false);
    let (_, base) = seed(&store, &original);
    let renamed = changed("a", "new.txt", "2026-01-02T00:00:00Z");
    let restored = changed("a", "a.txt", "2026-01-03T00:00:00Z");
    let contents = temporary.path().join("contents");
    std::fs::write(&contents, b"edit").unwrap();
    server.resolve(&original, &[]);
    server.reply("/api/v4/file/rename", &renamed);
    server.error("/api/v4/file/upload", 403);
    server.resolve(&renamed, &[]);
    server.resolve(&renamed, &[]);
    server.reply("/api/v4/file/rename", &restored);
    let error = execute(
        store,
        modification(&base, "new.txt", Some(contents.clone())),
        Arc::default(),
    )
    .await
    .unwrap_err();
    assert_eq!(ProviderError::from_error(&error).code, "permission");
    assert!(error.to_string().contains("rolled back"));
    let store = reopened(temporary.path(), &domain);
    assert_eq!(
        store.state().unwrap().mutations[&base.id].phase,
        MutationPhase::RolledBack
    );

    let mut uploaded = renamed.clone();
    uploaded.primary_entity = Some("v2".into());
    server.resolve(&restored, &[]);
    server.reply("/api/v4/file/rename", &renamed);
    server.reply(
        "/api/v4/file/upload",
        cloudreve_api::models::explorer::UploadCredential {
            session_id: "session".into(),
            expires: 9_999_999_999,
            chunk_size: 4,
            ..Default::default()
        },
    );
    server.reply("/api/v4/file/upload/session/0", Value::Null);
    server.resolve(&uploaded, &[]);
    let value = execute(
        store,
        modification(&base, "new.txt", Some(contents.clone())),
        Arc::default(),
    )
    .await
    .unwrap();
    assert_eq!(value["content_version"], "v2");

    server.resolve(&uploaded, &[]);
    let store = reopened(temporary.path(), &domain);
    let value = execute(
        store,
        modification(&base, "new.txt", Some(contents)),
        Arc::default(),
    )
    .await
    .unwrap();
    assert_eq!(value["content_version"], "v2");
    let requests = server.done();
    assert_eq!(
        requests
            .iter()
            .filter(|request| request.path == "/api/v4/file/upload")
            .count(),
        2
    );
    assert!(
        requests
            .iter()
            .all(|request| request.path != "/api/v4/file/url")
    );
}

#[tokio::test]
async fn rollback_failure_is_explicit_and_retains_recovery_state() {
    let server = Server::new().await;
    let temporary = tempfile::tempdir().unwrap();
    let store = store(temporary.path(), &server.origin);
    let state_path = store.directory.join("state.json");
    let original = file("a", "a.txt", false);
    let (_, base) = seed(&store, &original);
    let renamed = changed("a", "new.txt", "2026-01-02T00:00:00Z");
    let contents = temporary.path().join("contents");
    std::fs::write(&contents, b"edit").unwrap();
    server.resolve(&original, &[]);
    server.reply("/api/v4/file/rename", &renamed);
    server.error("/api/v4/file/upload", 403);
    server.resolve(&renamed, &[]);
    server.resolve(&renamed, &[]);
    server.error("/api/v4/file/rename", 403);
    let error = execute(
        store,
        modification(&base, "new.txt", Some(contents)),
        Arc::default(),
    )
    .await
    .unwrap_err();
    assert_eq!(ProviderError::from_error(&error).code, "rollback_failed");
    assert!(error.to_string().contains("Operation failed"));
    assert!(error.to_string().contains("Rollback failed"));
    let state: Snapshot = crate::store::read_json(&state_path).unwrap();
    assert_eq!(state.mutations[&base.id].phase, MutationPhase::Failed);
    assert!(state.mutations[&base.id].pending.is_some());
    server.done();
}

#[tokio::test]
async fn interrupted_rename_is_compensated_from_durable_intent() {
    let server = Server::new().await;
    let temporary = tempfile::tempdir().unwrap();
    let store = store(temporary.path(), &server.origin);
    let original = file("a", "a.txt", false);
    let (_, base) = seed(&store, &original);
    let renamed = changed("a", "new.txt", "2026-01-02T00:00:00Z");
    let restored = changed("a", "a.txt", "2026-01-03T00:00:00Z");
    let mut state = store.state().unwrap();
    state.mutations.insert(
        base.id.clone(),
        MutationRecord {
            key: "interrupted".into(),
            base_content: base.content_version.clone(),
            base_metadata: base.metadata_version.clone(),
            original: base.clone(),
            expected: base.clone(),
            undo: vec![],
            pending: Some(MutationStep::Rename {
                name: "new.txt".into(),
            }),
            phase: MutationPhase::Applying,
            error: None,
        },
    );
    store.save_state(&state).unwrap();
    server.resolve(&renamed, &[]);
    server.resolve(&renamed, &[]);
    server.resolve(&renamed, &[]);
    server.reply("/api/v4/file/rename", restored);
    let value = execute(store, modification(&base, "a.txt", None), Arc::default())
        .await
        .unwrap();
    assert_eq!(value["name"], "a.txt");
    let requests = server.done();
    assert_eq!(
        requests
            .iter()
            .filter(|request| request.path == "/api/v4/file/rename")
            .count(),
        1
    );
}

#[tokio::test]
async fn failed_rename_after_move_compensates_back_to_original_parent() {
    let server = Server::new().await;
    let temporary = tempfile::tempdir().unwrap();
    let store = store(temporary.path(), &server.origin);
    let original = file("a", "a.txt", false);
    let (_, base) = seed(&store, &original);
    let target = file("target", "target", true);
    let mut moved = changed("a", "a.txt", "2026-01-02T00:00:00Z");
    moved.path = "cloudreve://my/work/target/a.txt".into();
    let restored = changed("a", "a.txt", "2026-01-03T00:00:00Z");
    server.resolve(&original, &[]);
    server.resolve(&target, &[]);
    server.resolve(&target, &[]);
    server.reply("/api/v4/file/move", Value::Null);
    server.resolve(&moved, std::slice::from_ref(&target));
    server.error("/api/v4/file/rename", 403);
    server.resolve(&moved, std::slice::from_ref(&target));
    server.resolve(&moved, std::slice::from_ref(&target));
    server.resolve(&file("root", "work", true), &[]);
    server.reply("/api/v4/file/move", Value::Null);
    server.resolve(&restored, &[]);
    let error = execute(
        store,
        Operation::Modify {
            id: base.id,
            content_version: base.content_version,
            metadata_version: base.metadata_version,
            name: Some("new.txt".into()),
            parent: Some("1:target".into()),
            contents: None,
        },
        Arc::default(),
    )
    .await
    .unwrap_err();
    assert!(error.to_string().contains("rolled back"));
    let requests = server.done();
    let moves: Vec<_> = requests
        .iter()
        .filter(|request| request.path == "/api/v4/file/move")
        .collect();
    assert_eq!(moves.len(), 2);
    assert_eq!(moves[1].body["dst"], "cloudreve://my/work");
}

#[tokio::test]
async fn recursive_delete_uses_server_trash_and_removes_cached_descendants() {
    let server = Server::new().await;
    let temporary = tempfile::tempdir().unwrap();
    let store = store(temporary.path(), &server.origin);
    let path = store.directory.join("state.json");
    let folder = file("folder", "folder", true);
    let (_, base) = seed(&store, &folder);
    let mut state = store.state().unwrap();
    state
        .upsert(Item::from_remote(&file("child", "child", false), base.id.clone(), false).unwrap());
    store.save_state(&state).unwrap();
    server.resolve(&folder, &[]);
    server.reply("/api/v4/file", Value::Null);
    execute(
        store,
        Operation::Delete {
            id: base.id,
            content_version: base.content_version,
            metadata_version: base.metadata_version,
            recursive: true,
        },
        Arc::default(),
    )
    .await
    .unwrap();
    let state: Snapshot = crate::store::read_json(&path).unwrap();
    assert!(!state.items.contains_key("0:child"));
    assert!(!state.items.contains_key("1:folder"));
    assert_eq!(
        server.done().last().unwrap().body["skip_soft_delete"],
        false
    );
}

#[tokio::test]
async fn cancellation_after_rename_compensates_before_completing() {
    let server = Server::new().await;
    let temporary = tempfile::tempdir().unwrap();
    let store = store(temporary.path(), &server.origin);
    let state_path = store.directory.join("state.json");
    let original = file("a", "a.txt", false);
    let (_, base) = seed(&store, &original);
    let renamed = changed("a", "new.txt", "2026-01-02T00:00:00Z");
    let restored = changed("a", "a.txt", "2026-01-03T00:00:00Z");
    let contents = temporary.path().join("contents");
    std::fs::write(&contents, b"edit").unwrap();
    let control = Arc::<OperationControl>::default();
    let cancel = control.cancel.clone();
    server.resolve(&original, &[]);
    server.reply("/api/v4/file/rename", &renamed);
    server
        .state
        .replies
        .lock()
        .unwrap()
        .back_mut()
        .unwrap()
        .action = Some(Box::new(move || cancel.cancel()));
    server.resolve(&renamed, &[]);
    server.resolve(&renamed, &[]);
    server.reply("/api/v4/file/rename", &restored);
    let error = execute(
        store,
        modification(&base, "new.txt", Some(contents)),
        control,
    )
    .await
    .unwrap_err();
    assert_eq!(ProviderError::from_error(&error).code, "cancelled");
    let state: Snapshot = crate::store::read_json(&state_path).unwrap();
    assert_eq!(state.mutations[&base.id].phase, MutationPhase::RolledBack);
    assert!(
        server
            .done()
            .iter()
            .all(|request| request.path != "/api/v4/file/upload")
    );
}

#[tokio::test]
async fn failed_upload_undoes_multiple_metadata_steps_in_reverse_order() {
    let server = Server::new().await;
    let temporary = tempfile::tempdir().unwrap();
    let store = store(temporary.path(), &server.origin);
    let original = file("a", "a.txt", false);
    let (_, base) = seed(&store, &original);
    let target = file("target", "target", true);
    let mut moved = changed("a", "a.txt", "2026-01-02T00:00:00Z");
    moved.path = "cloudreve://my/work/target/a.txt".into();
    let mut renamed = changed("a", "new.txt", "2026-01-03T00:00:00Z");
    renamed.path = "cloudreve://my/work/target/new.txt".into();
    let restored = changed("a", "a.txt", "2026-01-04T00:00:00Z");
    let contents = temporary.path().join("contents");
    std::fs::write(&contents, b"edit").unwrap();
    server.resolve(&original, &[]);
    server.resolve(&target, &[]);
    server.resolve(&target, &[]);
    server.reply("/api/v4/file/move", Value::Null);
    server.resolve(&moved, std::slice::from_ref(&target));
    server.reply("/api/v4/file/rename", &renamed);
    server.error("/api/v4/file/upload", 403);
    server.resolve(&renamed, std::slice::from_ref(&target));
    server.resolve(&renamed, std::slice::from_ref(&target));
    server.reply("/api/v4/file/rename", &moved);
    server.resolve(&moved, std::slice::from_ref(&target));
    server.resolve(&file("root", "work", true), &[]);
    server.reply("/api/v4/file/move", Value::Null);
    server.resolve(&restored, &[]);
    let error = execute(
        store,
        Operation::Modify {
            id: base.id,
            content_version: base.content_version,
            metadata_version: base.metadata_version,
            name: Some("new.txt".into()),
            parent: Some("1:target".into()),
            contents: Some(contents),
        },
        Arc::default(),
    )
    .await
    .unwrap_err();
    assert!(error.to_string().contains("rolled back"));
    let requests = server.done();
    let metadata_operations: Vec<_> = requests
        .iter()
        .filter(|request| {
            ["/api/v4/file/rename", "/api/v4/file/move"].contains(&request.path.as_str())
        })
        .map(|request| request.path.as_str())
        .collect();
    assert_eq!(
        metadata_operations,
        [
            "/api/v4/file/move",
            "/api/v4/file/rename",
            "/api/v4/file/rename",
            "/api/v4/file/move"
        ]
    );
}

#[tokio::test]
async fn ambiguous_uploaded_version_is_reported_instead_of_overwriting_another_client() {
    let server = Server::new().await;
    let temporary = tempfile::tempdir().unwrap();
    let store = store(temporary.path(), &server.origin);
    let original = file("a", "a.txt", false);
    let (_, base) = seed(&store, &original);
    let renamed = changed("a", "new.txt", "2026-01-02T00:00:00Z");
    let mut concurrent = renamed.clone();
    concurrent.primary_entity = Some("v2".into());
    let contents = temporary.path().join("contents");
    std::fs::write(&contents, b"edit").unwrap();
    server.resolve(&original, &[]);
    server.reply("/api/v4/file/rename", &renamed);
    server.error("/api/v4/file/upload", 500);
    server.resolve(&concurrent, &[]);
    let error = execute(
        store,
        modification(&base, "new.txt", Some(contents)),
        Arc::default(),
    )
    .await
    .unwrap_err();
    assert_eq!(ProviderError::from_error(&error).code, "rollback_failed");
    assert!(error.to_string().contains("ambiguous"));
    assert_eq!(
        server
            .done()
            .iter()
            .filter(|request| request.path == "/api/v4/file/rename")
            .count(),
        1
    );
}

#[tokio::test]
async fn ffi_cancellation_during_recovery_does_not_drop_the_compensation_future() {
    use crate::ffi::{crfp_begin, crfp_call, crfp_cancel, crfp_end, crfp_free};
    use std::ffi::{CStr, CString};
    let server = Server::new().await;
    let temporary = tempfile::tempdir().unwrap();
    let store = store(temporary.path(), &server.origin);
    let domain = store.config().unwrap().id;
    let state_path = store.directory.join("state.json");
    let original = file("a", "a.txt", false);
    let (_, base) = seed(&store, &original);
    let renamed = changed("a", "new.txt", "2026-01-02T00:00:00Z");
    let restored = changed("a", "a.txt", "2026-01-03T00:00:00Z");
    let mut state = store.state().unwrap();
    state.mutations.insert(
        base.id.clone(),
        MutationRecord {
            key: "interrupted".into(),
            base_content: base.content_version.clone(),
            base_metadata: base.metadata_version.clone(),
            original: base.clone(),
            expected: base.clone(),
            undo: vec![],
            pending: Some(MutationStep::Rename {
                name: "new.txt".into(),
            }),
            phase: MutationPhase::Applying,
            error: None,
        },
    );
    store.save_state(&state).unwrap();
    drop(store);
    let request_id = CString::new(uuid::Uuid::new_v4().to_string()).unwrap();
    let cancelled_id = request_id.clone();
    server.resolve(&renamed, &[]);
    server.resolve(&renamed, &[]);
    server
        .state
        .replies
        .lock()
        .unwrap()
        .back_mut()
        .unwrap()
        .action = Some(Box::new(move || unsafe {
        crfp_cancel(cancelled_id.as_ptr())
    }));
    server.resolve(&renamed, &[]);
    server.reply("/api/v4/file/rename", restored);
    let request = CString::new(json!({
        "request_id": request_id.to_str().unwrap(), "storage_path": temporary.path(), "domain_id": domain,
        "operation": { "kind": "modify", "id": base.id, "content_version": base.content_version,
            "metadata_version": base.metadata_version, "name": "a.txt" },
    }).to_string()).unwrap();
    let result: Value = tokio::task::spawn_blocking(move || unsafe {
        assert!(crfp_begin(request_id.as_ptr()));
        let response = crfp_call(request.as_ptr());
        let result = serde_json::from_slice(CStr::from_ptr(response).to_bytes()).unwrap();
        crfp_free(response);
        crfp_end(request_id.as_ptr());
        result
    })
    .await
    .unwrap();
    assert_eq!(result["error"]["code"], "cancelled");
    let state: Snapshot = crate::store::read_json(&state_path).unwrap();
    assert_eq!(state.mutations[&base.id].phase, MutationPhase::RolledBack);
    assert_eq!(state.items[&base.id].name, "a.txt");
    server.done();
}

#[tokio::test]
async fn metadata_response_cannot_rebase_upload_onto_another_clients_content_version() {
    let server = Server::new().await;
    let temporary = tempfile::tempdir().unwrap();
    let store = store(temporary.path(), &server.origin);
    let original = file("a", "a.txt", false);
    let (_, base) = seed(&store, &original);
    let mut renamed = changed("a", "new.txt", "2026-01-02T00:00:00Z");
    renamed.primary_entity = Some("concurrent-version".into());
    let contents = temporary.path().join("contents");
    std::fs::write(&contents, b"edit").unwrap();
    server.resolve(&original, &[]);
    server.reply("/api/v4/file/rename", &renamed);
    server.resolve(&renamed, &[]);
    let error = execute(
        store,
        modification(&base, "new.txt", Some(contents)),
        Arc::default(),
    )
    .await
    .unwrap_err();
    assert_eq!(ProviderError::from_error(&error).code, "rollback_failed");
    assert!(error.to_string().contains("not rebased"));
    assert!(
        server
            .done()
            .iter()
            .all(|request| request.path != "/api/v4/file/upload")
    );
}
