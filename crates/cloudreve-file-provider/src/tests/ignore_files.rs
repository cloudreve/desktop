use super::*;

/// A drive with `a.jpg` and `folder/b.jpg`, and an empty folder on disk where macOS shows it.
fn drive(server: &Server) -> (tempfile::TempDir, String, PathBuf) {
    let directory = tempfile::tempdir().unwrap();
    let store = store(directory.path(), &server.origin);
    let mut nested = file("b", "b.jpg", false);
    nested.path = "cloudreve://my/work/folder/b.jpg".into();
    seed(&store, &file("a", "a.jpg", false));
    let mut state = store.state().unwrap();
    state.upsert(Item::from_remote(&file("f", "folder", true), ROOT.into(), false).unwrap());
    state.upsert(Item::from_remote(&nested, "1:f".into(), false).unwrap());
    store.save_state(&state).unwrap();
    let id = store.config().unwrap().id;
    let local = directory.path().join("local");
    std::fs::create_dir_all(local.join("folder")).unwrap();
    (directory, id, local)
}

async fn run(
    directory: &tempfile::TempDir,
    id: &str,
    local: &std::path::Path,
    operation: Operation,
) -> Result<Value, String> {
    let control = OperationControl::default();
    control.local_root.set(local.into()).unwrap();
    let store = DomainStore::open(directory.path(), id, &CancellationToken::new()).unwrap();
    execute(store, operation, Arc::new(control))
        .await
        .map_err(|error| ProviderError::from_error(&error).code)
}

#[tokio::test]
async fn ignored_items_are_excluded_and_only_then_deleted_from_the_cloud() {
    let server = Server::new().await;
    let (directory, id, local) = drive(&server);
    let ignored = async || {
        run(&directory, &id, &local, Operation::IgnoredItems).await.unwrap()["retry_ids"].clone()
    };
    assert_eq!(ignored().await, json!([]));
    std::fs::write(local.join(".ignore"), "*.jpg\n").unwrap();
    assert_eq!(ignored().await, json!(["0:a", "0:b"]));
    std::fs::write(local.join(".ignore"), "").unwrap();
    std::fs::write(local.join("folder/.ignore"), "").unwrap();
    assert_eq!(ignored().await, json!(["1:f"]));

    let folder = file("f", "folder", true);
    let version = Item::from_remote(&folder, ROOT.into(), false).unwrap();
    let modify = Operation::Modify {
        id: "1:f".into(),
        content_version: version.content_version.clone(),
        metadata_version: version.metadata_version.clone(),
        name: None,
        parent: None,
        contents: None,
    };
    server.resolve(&folder, &[]);
    assert_eq!(run(&directory, &id, &local, modify).await.unwrap_err(), "excluded");

    // The blank ignore file itself stays on the device too
    let contents = directory.path().join("contents");
    std::fs::write(&contents, "").unwrap();
    server.resolve(&folder, &[]);
    let create = Operation::Create {
        request_id: "template".into(),
        parent: "1:f".into(),
        name: ".ignore".into(),
        folder: false,
        contents: Some(contents),
    };
    assert_eq!(run(&directory, &id, &local, create).await.unwrap_err(), "excluded");
    assert!(server.state.requests.lock().unwrap().iter().all(|r| r.path == "/api/v4/file/info"));

    let delete = Operation::Delete {
        id: "1:f".into(),
        content_version: version.content_version,
        metadata_version: version.metadata_version,
        recursive: true,
    };
    server.resolve(&folder, &[]);
    server.reply("/api/v4/file", Value::Null);
    assert_eq!(
        run(&directory, &id, &local, delete).await.unwrap(),
        json!({ "kept_on_device": true })
    );
    server.done();
}

#[tokio::test]
async fn drive_patterns_keep_new_items_out_and_never_remove_synchronized_ones() {
    let server = Server::new().await;
    let (directory, id, local) = drive(&server);
    let store = DomainStore::open(directory.path(), &id, &CancellationToken::new()).unwrap();
    let mut config = store.config().unwrap();
    config.ignore_patterns = vec!["*.jpg".into(), "folder".into()];
    store.save_config(&config).unwrap();
    drop(store);
    let ignored = run(&directory, &id, &local, Operation::IgnoredItems).await.unwrap();
    assert_eq!(ignored["retry_ids"], json!([]));

    let contents = directory.path().join("contents");
    std::fs::write(&contents, "new").unwrap();
    server.reply("/api/v4/file/info", file("root", "work", true));
    let create = Operation::Create {
        request_id: "template".into(),
        parent: ROOT.into(),
        name: "new.jpg".into(),
        folder: false,
        contents: Some(contents),
    };
    assert_eq!(run(&directory, &id, &local, create).await.unwrap_err(), "excluded");

    let version = Item::from_remote(&file("a", "a.jpg", false), ROOT.into(), false).unwrap();
    let delete = Operation::Delete {
        id: "0:a".into(),
        content_version: version.content_version,
        metadata_version: version.metadata_version,
        recursive: true,
    };
    server.resolve(&file("a", "a.jpg", false), &[]);
    server.reply("/api/v4/file", Value::Null);
    assert_eq!(run(&directory, &id, &local, delete).await.unwrap(), json!({}));
    server.done();
}

#[tokio::test]
async fn turning_off_virtual_files_marks_the_top_level_and_reports_it() {
    let server = Server::new().await;
    let (directory, id, local) = drive(&server);
    let open = || DomainStore::open(directory.path(), &id, &CancellationToken::new()).unwrap();
    for disabled in [true, false] {
        let store = open();
        let anchor = store.state().unwrap().anchor();
        let mut config = store.config().unwrap();
        config.disable_virtual_files = disabled;
        store.save_config(&config).unwrap();
        drop(store);
        run(&directory, &id, &local, Operation::Anchor).await.unwrap();
        let state = open().state().unwrap();
        assert_eq!(state.items["0:a"].keep_downloaded, disabled);
        assert_eq!(state.items["1:f"].keep_downloaded, disabled);
        assert!(!state.items["0:b"].keep_downloaded);
        let changed = state.changes(WORKING_SET, &anchor).unwrap();
        assert_eq!(changed.items.len(), 2);
        // The mark is local: it must not look like a remote change
        let version = Item::from_remote(&file("a", "a.jpg", false), ROOT.into(), false).unwrap();
        let current = &state.items["0:a"];
        assert!(current.check_version(&version.content_version, &version.metadata_version).is_ok());
    }
    server.done();
}
