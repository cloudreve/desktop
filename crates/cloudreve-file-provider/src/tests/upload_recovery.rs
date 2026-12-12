use super::*;
use cloudreve_api::models::explorer::{UploadCredential, metadata};
use cloudreve_sync::{inventory::InventoryDb, uploader::UploadSession};

fn modify(base: Item, contents: PathBuf) -> Operation {
    Operation::Modify {
        id: base.id, content_version: base.content_version, metadata_version: base.metadata_version,
        name: None, parent: None, contents: Some(contents),
    }
}

fn credential(id: &str) -> UploadCredential {
    UploadCredential { session_id: id.into(), expires: 9_999_999_999, chunk_size: 4, ..Default::default() }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn file_provider_cancellation_interrupts_an_active_chunk_and_waits_for_session_cleanup() {
    let server = Server::new().await;
    let root = tempfile::tempdir().unwrap();
    let store = store(root.path(), &server.origin);
    let directory = store.directory.clone();
    let (_, base) = seed(&store, &file("a", "a.txt", false));
    let contents = root.path().join("local");
    std::fs::write(&contents, b"data").unwrap();
    server.resolve(&file("a", "a.txt", false), &[]);
    server.reply("/api/v4/file/upload", credential("session"));
    let started = Arc::new(tokio::sync::Notify::new());
    let signal = started.clone();
    let (release, wait) = std::sync::mpsc::channel::<()>();
    server.state.replies.lock().unwrap().push_back(Reply {
        path: "/api/v4/file/upload/session/0", body: json!({"code":0,"data":null}), raw: None,
        action: Some(Box::new(move || {
            signal.notify_one();
            let _ = wait.recv_timeout(std::time::Duration::from_secs(10));
        })),
    });
    server.reply("/api/v4/file/upload", Value::Null);
    let control = Arc::new(OperationControl::default());
    let execution_control = control.clone();
    let operation = tokio::spawn(async move {
        execute(store, modify(base, contents), execution_control).await
    });
    tokio::time::timeout(std::time::Duration::from_secs(5), started.notified()).await.unwrap();
    control.cancel.cancel();
    let outcome = tokio::time::timeout(std::time::Duration::from_secs(3), operation).await;
    release.send(()).unwrap();
    let error = outcome.expect("Cancellation waited for the blocked HTTP response").unwrap().unwrap_err();
    assert_eq!(ProviderError::from_error(&error).code, "cancelled");
    assert!(InventoryDb::with_path(directory.join("uploads.sqlite")).unwrap().get_upload_session_by_path(&root.path().join("local").to_string_lossy()).unwrap().is_none());
    assert!(server.done().iter().any(|request| request.path == "/api/v4/file/upload" && request.body["id"] == "session"));
}

#[tokio::test]
async fn cleanup_recovery_is_opt_in_and_preserves_the_windows_uploaders_default_behavior() {
    use cloudreve_sync::uploader::{Uploader, UploaderConfig, UploadParams};
    let server = Server::new().await;
    let root = tempfile::tempdir().unwrap();
    for recovery in [false, true] {
        let directory = root.path().join(if recovery { "provider" } else { "windows-default" });
        std::fs::create_dir(&directory).unwrap();
        let inventory = Arc::new(InventoryDb::with_path(directory.join("uploads.sqlite")).unwrap());
        let path = directory.join("local");
        std::fs::write(&path, b"data").unwrap();
        let client = cloudreve_api::Client::new(cloudreve_api::ClientConfig::new(&server.origin));
        client.set_tokens_with_expiry(&cloudreve_api::models::user::Token {
            access_token: TOKEN.into(), access_expires: "2999-01-01T00:00:00Z".into(),
            refresh_token: "test-refresh".into(), refresh_expires: "2999-01-01T00:00:00Z".into(),
        }).await.unwrap();
        let mut uploader = Uploader::new(Arc::new(client), inventory.clone(), UploaderConfig {
            max_retries: 0, ..Default::default()
        });
        if recovery { uploader = uploader.with_failed_session_recovery(); }
        server.reply("/api/v4/file/upload", credential("session"));
        server.error("/api/v4/file/upload/session/0", 403);
        server.error("/api/v4/file/upload", 500);
        let snapshot = cloudreve_sync::cfapi::snapshot::FileSnapshot::open(&path)
            .await
            .expect("snapshot of the local file");
        let error = uploader.upload(UploadParams {
            local_path: path, remote_uri: "cloudreve://my/new.txt".into(), mime_type: None,
            last_modified: None, overwrite: false, previous_version: String::new(),
            task_id: "task".into(), drive_id: "drive".into(),
        }, &snapshot, Arc::new(OperationControl::default())).await.unwrap_err();
        assert_eq!(inventory.get_upload_session("task").unwrap().is_some(), recovery);
        assert_eq!(error.to_string().contains("retained for recovery"), recovery);
    }
    server.done();
}

#[tokio::test]
async fn chunk_failure_preserves_its_error_and_finishes_cleanup_without_cancelling_the_request() {
    let server = Server::new().await;
    let root = tempfile::tempdir().unwrap();
    let store = store(root.path(), &server.origin);
    let (_, base) = seed(&store, &file("a", "a.txt", false));
    let contents = root.path().join("local");
    std::fs::write(&contents, b"edit").unwrap();
    server.resolve(&file("a", "a.txt", false), &[]);
    server.reply("/api/v4/file/upload", credential("session"));
    for _ in 0..4 { server.error("/api/v4/file/upload/session/0", 403); }
    server.reply("/api/v4/file/upload", Value::Null);
    let control = Arc::new(OperationControl::default());
    let error = execute(store, modify(base, contents), control.clone()).await.unwrap_err();
    assert!(!control.cancel.is_cancelled());
    assert_ne!(ProviderError::from_error(&error).code, "cancelled");
    assert!(server.done().iter().any(|request| request.path == "/api/v4/file/upload" && request.body["id"] == "session"));
}

#[tokio::test]
async fn interrupted_uploads_are_identified_by_remote_uri_not_temporary_path_and_completed_files_are_protected() {
    let server = Server::new().await;
    let root = tempfile::tempdir().unwrap();
    for unfinished in [true, false] {
        let store = store(root.path(), &server.origin);
        let config = store.config().unwrap();
        let remote = file("a", "a.txt", false);
        let (_, base) = seed(&store, &remote);
        let inventory = InventoryDb::with_path(store.directory.join("uploads.sqlite")).unwrap();
        inventory.insert_upload_session(&UploadSession::new(
            "old-task".into(), config.id, "old-temporary-path".into(), remote.path.clone(), 4, credential("old-session"),
        )).unwrap();
        let contents = root.path().join("new-temporary-path");
        std::fs::write(&contents, b"edit").unwrap();
        server.resolve(&remote, &[]);
        let mut listed = remote.clone();
        if unfinished {
            listed.metadata = Some(std::collections::HashMap::from([(metadata::UPLOAD_SESSION_ID.into(), "old-session".into())]));
        }
        server.reply("/api/v4/file", listing(vec![listed]));
        if unfinished {
            server.reply("/api/v4/file/upload", Value::Null);
            server.reply("/api/v4/file/upload", credential("session"));
            server.reply("/api/v4/file/upload/session/0", Value::Null);
            let mut updated = remote.clone();
            updated.primary_entity = Some("v2".into());
            server.resolve(&updated, &[]);
            execute(store, modify(base, contents), Arc::default()).await.unwrap();
        } else {
            let error = execute(store, modify(base, contents), Arc::default()).await.unwrap_err();
            assert_eq!(ProviderError::from_error(&error).code, "collision");
            assert!(inventory.get_upload_session("old-task").unwrap().is_some());
        }
    }
    assert_eq!(server.done().iter().filter(|request| request.path == "/api/v4/file/upload" && request.body["id"] == "old-session").count(), 1);
}

#[tokio::test]
async fn an_explicit_file_size_rejection_is_permanent_but_does_not_pin_a_failed_creation_intent() {
    let server = Server::new().await;
    let root = tempfile::tempdir().unwrap();
    let store = store(root.path(), &server.origin);
    let domain = store.config().unwrap().id;
    let contents = root.path().join("local");
    std::fs::write(&contents, b"edit").unwrap();
    server.reply("/api/v4/file/info", file("root", "work", true));
    server.error("/api/v4/file/upload", 40049);
    let error = execute(store, Operation::Create {
        request_id: "local-template".into(), parent: ROOT.into(), name: "large.txt".into(), folder: false, contents: Some(contents),
    }, Arc::default()).await.unwrap_err();
    assert_eq!(ProviderError::from_error(&error).code, "unsupported");
    let store = DomainStore::open(root.path(), &domain, &CancellationToken::new()).unwrap();
    assert!(store.state().unwrap().creates.is_empty());
    server.done();
}
