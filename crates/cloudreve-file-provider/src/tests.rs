use crate::{
    backend::execute,
    ffi::OperationControl,
    model::{Item, Operation, ProviderError, ROOT, WORKING_SET},
    store::{DomainStore, Snapshot},
};
use axum::{
    Router,
    body::{Body, to_bytes},
    extract::{Request, State},
    response::{IntoResponse, Response},
};
use cloudreve_api::{
    boolset::Boolset,
    models::explorer::{FileResponse, ListResponse},
};
use cloudreve_sync::{Credentials, DriveConfig};
use serde_json::{Value, json};
use std::{
    collections::{BTreeMap, VecDeque},
    path::PathBuf,
    sync::{Arc, Mutex},
};
use tokio_util::sync::CancellationToken;

#[cfg(target_os = "macos")]
mod events;
mod ignore_files;
mod lazy_directories;
mod mutations;
mod shell;
mod conflicts;
mod upload_recovery;

struct Reply {
    path: &'static str,
    body: Value,
    raw: Option<Vec<u8>>,
    action: Option<Box<dyn FnOnce() + Send>>,
}

#[derive(Clone, Debug)]
struct Recorded {
    path: String,
    body: Value,
    query: BTreeMap<String, String>,
    authorization: String,
    bytes: Vec<u8>,
}

#[derive(Default)]
struct Mock {
    replies: Mutex<VecDeque<Reply>>,
    requests: Mutex<Vec<Recorded>>,
    mismatches: Mutex<Vec<String>>,
    streams: Mutex<VecDeque<tokio::sync::mpsc::UnboundedReceiver<Vec<u8>>>>,
}

struct Server {
    origin: String,
    state: Arc<Mock>,
    task: tokio::task::JoinHandle<()>,
}

impl Drop for Server {
    fn drop(&mut self) {
        self.task.abort();
    }
}

impl Server {
    async fn new() -> Self {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let origin = format!("http://{}", listener.local_addr().unwrap());
        let state = Arc::new(Mock::default());
        let router = Router::new()
            .fallback(mock_handler)
            .with_state(state.clone());
        let task = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
        Self {
            origin,
            state,
            task,
        }
    }

    fn reply(&self, path: &'static str, data: impl serde::Serialize) {
        self.state.replies.lock().unwrap().push_back(Reply {
            path,
            body: json!({"code": 0, "msg": "", "data": data}),
            raw: None,
            action: None,
        });
    }

    fn error(&self, path: &'static str, code: i32) {
        self.state.replies.lock().unwrap().push_back(Reply {
            path,
            body: json!({"code": code, "msg": "test failure", "data": null}),
            raw: None,
            action: None,
        });
    }

    #[cfg_attr(not(target_os = "macos"), allow(dead_code))]
    fn stream(&self) -> tokio::sync::mpsc::UnboundedSender<Vec<u8>> {
        let (sender, receiver) = tokio::sync::mpsc::unbounded_channel();
        self.state.streams.lock().unwrap().push_back(receiver);
        sender
            .send(b"event:subscribed\ndata:{}\n\n".to_vec())
            .unwrap();
        sender
    }

    fn resolve(&self, item: &FileResponse, parents: &[FileResponse]) {
        self.reply("/api/v4/file/info", file("root", "work", true));
        if item.id != "root" {
            self.reply("/api/v4/file/info", item);
            for parent in parents {
                self.reply("/api/v4/file/info", parent);
            }
        }
    }

    fn done(&self) -> Vec<Recorded> {
        assert!(
            self.state.replies.lock().unwrap().is_empty(),
            "Expected requests were not sent"
        );
        assert!(
            self.state.mismatches.lock().unwrap().is_empty(),
            "{:?}",
            self.state.mismatches.lock().unwrap()
        );
        self.state.requests.lock().unwrap().clone()
    }
}

async fn mock_handler(State(state): State<Arc<Mock>>, request: Request) -> Response {
    let url = reqwest::Url::parse(&format!("http://test{}", request.uri())).unwrap();
    let authorization = request
        .headers()
        .get("authorization")
        .and_then(|v| v.to_str().ok())
        .unwrap_or_default()
        .into();
    let is_json = request
        .headers()
        .get("content-type")
        .is_some_and(|value| value == "application/json");
    let bytes = to_bytes(request.into_body(), 1024 * 1024).await.unwrap();
    let body = if is_json && !bytes.is_empty() {
        serde_json::from_slice(&bytes).unwrap()
    } else {
        Value::Null
    };
    state.requests.lock().unwrap().push(Recorded {
        path: url.path().into(),
        query: url
            .query_pairs()
            .map(|(k, v)| (k.into_owned(), v.into_owned()))
            .collect(),
        body,
        authorization,
        bytes: bytes.to_vec(),
    });
    if url.path() == "/api/v4/file/events"
        && state
            .replies
            .lock()
            .unwrap()
            .front()
            .is_none_or(|reply| reply.path != "/api/v4/file/events")
    {
        let receiver = state.streams.lock().unwrap().pop_front();
        if let Some(receiver) = receiver {
            let stream = futures::stream::unfold(receiver, |mut receiver| async {
                receiver
                    .recv()
                    .await
                    .map(|bytes| (Ok::<_, std::convert::Infallible>(bytes), receiver))
            });
            return Response::builder()
                .header("content-type", "text/event-stream")
                .body(Body::from_stream(stream))
                .unwrap();
        }
    }
    let reply = state.replies.lock().unwrap().pop_front();
    let Some(mut reply) = reply else {
        state
            .mismatches
            .lock()
            .unwrap()
            .push(format!("Unexpected request to {}", url.path()));
        return axum::http::StatusCode::INTERNAL_SERVER_ERROR.into_response();
    };
    if reply.path != url.path() {
        state.mismatches.lock().unwrap().push(format!(
            "Expected {}, got {}",
            reply.path,
            url.path()
        ));
    }
    if let Some(action) = reply.action {
        action();
    }
    if let Some(raw) = reply.raw {
        return Response::new(Body::from(raw));
    }
    // The real file-info endpoint only loads sharing state with extended=true.
    if url.path() == "/api/v4/file/info"
        && !url.query_pairs().any(|(key, value)| key == "extended" && value == "true")
        && let Some(data) = reply.body.get_mut("data").and_then(Value::as_object_mut)
    {
        data.remove("shared");
        data.remove("extended_info");
    }
    // Directory fixtures use the requested URI for the standard parent metadata.
    // Raw/malformed responses (including null data) remain unchanged.
    if let Some(data) = reply.body.get_mut("data")
        && data.get("files").is_some_and(Value::is_array)
        && data.get("pagination").is_some()
        && data.get("parent").is_none()
        && let Some(uri) = url
            .query_pairs()
            .find(|(key, _)| key == "uri")
            .map(|(_, value)| value.into_owned())
    {
        let parent = FileResponse {
            id: "listing-parent".into(),
            file_type: 1,
            name: "parent".into(),
            path: uri,
            ..Default::default()
        };
        data["parent"] = serde_json::to_value(parent).unwrap();
    }
    axum::Json(reply.body).into_response()
}

fn file(id: &str, name: &str, folder: bool) -> FileResponse {
    let mut capabilities = Boolset::new();
    for bit in [0, 1, 6, 7, 9, 14, 15, 16, 19] {
        capabilities.set(bit, true);
    }
    FileResponse {
        id: id.into(),
        name: name.into(),
        file_type: i32::from(folder),
        path: if id == "root" {
            "cloudreve://my/work".into()
        } else {
            format!("cloudreve://my/work/{name}")
        },
        size: if folder { 0 } else { 4 },
        created_at: "2026-01-01T00:00:00Z".into(),
        updated_at: "2026-01-01T00:00:00Z".into(),
        primary_entity: Some("v1".into()),
        capability: Some(capabilities.to_base64()),
        ..Default::default()
    }
}

fn listing(files: Vec<FileResponse>) -> ListResponse {
    ListResponse {
        files,
        ..Default::default()
    }
}

const TOKEN: &str = "e30.eyJzY29wZXMiOlsiZmlsZSJdfQ.c2ln";

fn store(directory: &std::path::Path, origin: &str) -> DomainStore {
    let id = uuid::Uuid::new_v4().to_string();
    let store = DomainStore::open(directory, &id, &CancellationToken::new()).unwrap();
    store
        .save_config(&DriveConfig {
            id,
            name: "Test".into(),
            enabled: true,
            instance_url: origin.into(),
            remote_path: "cloudreve://my/work".into(),
            credentials: Credentials {
                access_token: Some(TOKEN.into()),
                access_expires: Some("2999-01-01T00:00:00Z".into()),
                refresh_token: "test-refresh".into(),
                refresh_expires: "2999-01-01T00:00:00Z".into(),
            },
            ..Default::default()
        })
        .unwrap();
    store
}

fn seed(store: &DomainStore, child: &FileResponse) -> (String, Item) {
    let mut state = Snapshot::default();
    let mut root = Item::from_remote(&file("root", "work", true), ROOT.into(), true).unwrap();
    root.name = "Test".into();
    let item = Item::from_remote(child, ROOT.into(), false).unwrap();
    state.replace(BTreeMap::from([
        (ROOT.into(), root),
        (item.id.clone(), item.clone()),
    ]));
    state.enumerated_directories.insert(ROOT.into());
    store.save_state(&state).unwrap();
    (state.anchor(), item)
}

#[tokio::test]
async fn reconciliation_handles_deleted_ids_returning_generic_errors_without_relisting_parents() {
    let server = Server::new().await;
    let temporary = tempfile::tempdir().unwrap();
    let store = store(temporary.path(), &server.origin);
    let domain = store.config().unwrap().id;
    let (anchor, _) = seed(&store, &file("old", "a.txt", false));
    server.reply("/api/v4/file/info", file("root", "work", true));
    server.reply("/api/v4/file", listing(vec![file("new", "a.txt", false)]));
    server.error("/api/v4/file/info", -1);
    let result = execute(
        store,
        Operation::Changes {
            container: WORKING_SET.into(),
            anchor,
        },
        Arc::default(),
    )
    .await
    .unwrap();
    assert_eq!(result["deleted"], json!(["0:old"]));
    assert_eq!(result["items"][0]["id"], "0:new");
    assert_eq!(
        server
            .state
            .requests
            .lock()
            .unwrap()
            .iter()
            .filter(|request| request.path == "/api/v4/file")
            .count(),
        1
    );

    // macOS may still ask for a recently deleted item's metadata while applying the tombstone.
    server.reply("/api/v4/file/info", file("root", "work", true));
    server.error("/api/v4/file/info", -1);
    server.reply("/api/v4/file", listing(vec![file("new", "a.txt", false)]));
    let store = DomainStore::open(temporary.path(), &domain, &CancellationToken::new()).unwrap();
    let error = execute(
        store,
        Operation::Item { id: "0:old".into() },
        Arc::default(),
    )
    .await
    .unwrap_err();
    assert_eq!(ProviderError::from_error(&error).code, "no_such_item");
    server.done();
}

#[tokio::test]
async fn generic_lookup_errors_never_delete_items_when_parent_confirmation_fails() {
    let server = Server::new().await;
    let temporary = tempfile::tempdir().unwrap();
    for malformed_success in [false, true] {
        let store = store(temporary.path(), &server.origin);
        seed(&store, &file("a", "a.txt", false));
        let state_path = store.directory.join("state.json");
        let before = std::fs::read(&state_path).unwrap();
        server.reply("/api/v4/file/info", file("root", "work", true));
        server.error("/api/v4/file/info", -1);
        if malformed_success {
            server.reply("/api/v4/file", Value::Null);
        } else {
            server.error("/api/v4/file", 403);
        }
        let error = execute(store, Operation::Item { id: "0:a".into() }, Arc::default())
            .await
            .unwrap_err();
        assert_ne!(ProviderError::from_error(&error).code, "no_such_item");
        assert_eq!(std::fs::read(state_path).unwrap(), before);
    }
    server.done();
}

#[tokio::test]
async fn generic_id_lookup_can_recover_an_existing_item_from_a_complete_parent_listing() {
    let server = Server::new().await;
    let temporary = tempfile::tempdir().unwrap();
    let store = store(temporary.path(), &server.origin);
    seed(&store, &file("a", "a.txt", false));
    server.reply("/api/v4/file/info", file("root", "work", true));
    server.error("/api/v4/file/info", -1);
    let mut renamed = file("a", "renamed.txt", false);
    renamed.primary_entity = Some("v2".into());
    server.reply("/api/v4/file", listing(vec![renamed]));
    let result = execute(store, Operation::Item { id: "0:a".into() }, Arc::default())
        .await
        .unwrap();
    assert_eq!(result["id"], "0:a");
    assert_eq!(result["name"], "renamed.txt");
    assert_eq!(result["content_version"], "v2");
    server.done();
}

#[tokio::test]
async fn personal_root_uses_listing_and_real_server_capabilities() {
    let server = Server::new().await;
    let temporary = tempfile::tempdir().unwrap();
    let store = store(temporary.path(), &server.origin);
    let mut config = store.config().unwrap();
    config.remote_path = "cloudreve://my".into();
    store.save_config(&config).unwrap();
    let mut root = file("root", "", true);
    root.path = "cloudreve://my".into();
    server.reply(
        "/api/v4/file",
        ListResponse {
            parent: Some(root),
            ..Default::default()
        },
    );
    let result = execute(store, Operation::Item { id: ROOT.into() }, Arc::default())
        .await
        .unwrap();
    assert_eq!(result["readable"], true);
    assert_eq!(result["creatable"], true);
    assert_eq!(result["name"], "Test");
    assert_eq!(server.done()[0].query["uri"], "cloudreve://my");
}

#[tokio::test]
async fn stale_edits_and_deletions_never_send_mutations() {
    let server = Server::new().await;
    let temporary = tempfile::tempdir().unwrap();
    let local = temporary.path().join("local");
    std::fs::write(&local, b"preserved local edits").unwrap();
    for delete in [false, true] {
        let store = store(temporary.path(), &server.origin);
        let (_, base) = seed(&store, &file("a", "a.txt", false));
        let mut newer = file("a", "a.txt", false);
        newer.primary_entity = Some("v2".into());
        server.reply("/api/v4/file/info", file("root", "work", true));
        server.reply("/api/v4/file/info", newer);
        let operation = if delete {
            Operation::Delete {
                id: base.id,
                content_version: base.content_version,
                metadata_version: base.metadata_version,
                recursive: false,
            }
        } else {
            Operation::Modify {
                id: base.id,
                content_version: base.content_version,
                metadata_version: base.metadata_version,
                name: None,
                parent: None,
                contents: Some(local.clone()),
            }
        };
        let error = execute(store, operation, Arc::default()).await.unwrap_err();
        assert_eq!(
            ProviderError::from_error(&error).code,
            if delete {
                "deletion_rejected"
            } else {
                "conflict"
            }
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
async fn partial_listing_and_unconfirmed_missing_items_do_not_advance_anchor() {
    let server = Server::new().await;
    let temporary = tempfile::tempdir().unwrap();
    for pagination_failure in [true, false] {
        let store = store(temporary.path(), &server.origin);
        let child = file("a", "a.txt", false);
        let (anchor, _) = seed(&store, &child);
        let state_path = store.directory.join("state.json");
        let before = std::fs::read(&state_path).unwrap();
        server.reply("/api/v4/file/info", file("root", "work", true));
        let mut page = listing(vec![]);
        if pagination_failure {
            page.pagination.page_size = 1;
            page.pagination.total_items = Some(2);
            server.reply("/api/v4/file", page);
            server.error("/api/v4/file", 500);
        } else {
            server.reply("/api/v4/file", page);
            server.reply("/api/v4/file/info", child);
        }
        let result = execute(
            store,
            Operation::Changes {
                container: WORKING_SET.into(),
                anchor,
            },
            Arc::default(),
        )
        .await;
        assert!(result.is_err());
        assert_eq!(before, std::fs::read(state_path).unwrap());
    }
    server.done();
}

#[tokio::test]
async fn replacing_same_path_emits_new_identity_and_confirmed_tombstone() {
    let server = Server::new().await;
    let temporary = tempfile::tempdir().unwrap();
    let store = store(temporary.path(), &server.origin);
    let (anchor, _) = seed(&store, &file("old", "a.txt", false));
    server.reply("/api/v4/file/info", file("root", "work", true));
    server.reply("/api/v4/file", listing(vec![file("new", "a.txt", false)]));
    server.error("/api/v4/file/info", 404);
    let value = execute(
        store,
        Operation::Changes {
            container: WORKING_SET.into(),
            anchor,
        },
        Arc::default(),
    )
    .await
    .unwrap();
    assert_eq!(value["deleted"], json!(["0:old"]));
    assert_eq!(value["items"][0]["id"], "0:new");
    server.done();
}

#[tokio::test]
async fn short_download_is_not_published_and_url_is_version_pinned() {
    let server = Server::new().await;
    let temporary = tempfile::tempdir().unwrap();
    let store = store(temporary.path(), &server.origin);
    server.reply("/api/v4/file/info", file("root", "work", true));
    server.reply("/api/v4/file/info", file("a", "a.txt", false));
    server.reply(
        "/api/v4/file/url",
        json!({"urls": [{"url": format!("{}/content", server.origin)}], "expires": ""}),
    );
    server.state.replies.lock().unwrap().push_back(Reply {
        path: "/content",
        body: Value::Null,
        raw: Some(b"abc".to_vec()),
        action: None,
    });
    let destination = temporary.path().join("download");
    let result = execute(
        store,
        Operation::Fetch {
            id: "0:a".into(),
            version: Some("v1".into()),
            destination: destination.clone(),
        },
        Arc::default(),
    )
    .await;
    assert!(result.is_err());
    assert!(!destination.exists());
    assert_eq!(server.done()[2].body["entity"], "v1");
}

#[tokio::test]
async fn downloads_do_not_lock_the_drive_and_return_its_current_name() {
    let server = Server::new().await;
    let temporary = tempfile::tempdir().unwrap();
    let store = store(temporary.path(), &server.origin);
    let domain = store.config().unwrap().id;
    server.reply("/api/v4/file/info", file("root", "work", true));
    server.reply("/api/v4/file/info", file("a", "a.txt", false));
    server.reply(
        "/api/v4/file/url",
        json!({"urls": [{"url": format!("{}/content", server.origin)}], "expires": ""}),
    );
    let root = temporary.path().to_owned();
    server.state.replies.lock().unwrap().push_back(Reply {
        path: "/content",
        body: Value::Null,
        raw: Some(b"abcd".to_vec()),
        // Waits forever if the drive is still locked
        action: Some(Box::new(move || {
            let store = DomainStore::open(&root, &domain, &CancellationToken::new()).unwrap();
            seed(&store, &file("a", "renamed.txt", false));
        })),
    });
    let destination = temporary.path().join("download");
    let operation = Operation::Fetch { id: "0:a".into(), version: None, destination: destination.clone() };
    let item = execute(store, operation, Arc::default()).await.unwrap();
    assert_eq!(std::fs::read(&destination).unwrap(), b"abcd");
    assert_eq!(item["name"], "renamed.txt");
    server.done();
}

#[tokio::test]
async fn known_files_are_checked_without_locking_the_drive_and_changed_ones_resolved() {
    for changed in [false, true] {
        let server = Server::new().await;
        let temporary = tempfile::tempdir().unwrap();
        let store = store(temporary.path(), &server.origin);
        let domain = store.config().unwrap().id;
        let known = file("a", "a.txt", false);
        seed(&store, &known);
        let mut remote = known.clone();
        if changed { remote.primary_entity = Some("v2".into()); }
        let root = temporary.path().to_owned();
        server.state.replies.lock().unwrap().push_back(Reply {
            path: "/api/v4/file/info",
            body: json!({"code": 0, "msg": "", "data": remote}),
            raw: None,
            // Waits forever if the drive is still locked
            action: Some(Box::new(move || {
                drop(DomainStore::open(&root, &domain, &CancellationToken::new()).unwrap());
            })),
        });
        if changed { server.resolve(&remote, &[]); }
        server.reply(
            "/api/v4/file/url",
            json!({"urls": [{"url": format!("{}/content", server.origin)}], "expires": ""}),
        );
        server.state.replies.lock().unwrap().push_back(Reply {
            path: "/content", body: Value::Null, raw: Some(b"abcd".to_vec()), action: None,
        });
        let destination = temporary.path().join("download");
        let operation = Operation::Fetch { id: "0:a".into(), version: None, destination: destination.clone() };
        let item = execute(store, operation, Arc::default()).await.unwrap();
        let version = if changed { "v2" } else { "v1" };
        assert_eq!(item["content_version"], version);
        assert_eq!(std::fs::read(&destination).unwrap(), b"abcd");
        let requests = server.done();
        assert_eq!(requests[requests.len() - 2].body["entity"], version);
    }
}

#[tokio::test]
async fn previews_do_not_lock_the_drive_and_can_be_missing() {
    let server = Server::new().await;
    let temporary = tempfile::tempdir().unwrap();
    let store = store(temporary.path(), &server.origin);
    seed(&store, &file("a", "a.jpg", false));
    let domain = store.config().unwrap().id;
    let destination = temporary.path().join("preview");
    let operation = || Operation::Thumbnail { id: "0:a".into(), destination: destination.clone() };

    server.error("/api/v4/file/thumb", 40071);
    execute(store, operation(), Arc::default()).await.unwrap();
    assert!(!destination.exists());

    let open = {
        let (root, domain) = (temporary.path().to_owned(), domain.clone());
        move || DomainStore::open(&root, &domain, &CancellationToken::new()).unwrap()
    };
    let store = open();
    server.state.replies.lock().unwrap().extend([
        Reply {
            path: "/api/v4/file/thumb",
            body: json!({"code": 0, "msg": "", "data": {"url": format!("{}/thumb", server.origin)}}),
            raw: None,
            // Waits forever if the drive is still locked
            action: Some(Box::new(move || drop(open()))),
        },
        Reply { path: "/thumb", body: Value::Null, raw: Some(b"image".to_vec()), action: None },
    ]);
    execute(store, operation(), Arc::default()).await.unwrap();
    assert_eq!(std::fs::read(&destination).unwrap(), b"image");
    assert_eq!(server.done()[1].query["uri"], "cloudreve://my/work/a.jpg");
}

#[tokio::test]
async fn upload_uses_shared_uploader_with_server_side_version_guard() {
    let server = Server::new().await;
    let temporary = tempfile::tempdir().unwrap();
    let store = store(temporary.path(), &server.origin);
    let (_, base) = seed(&store, &file("a", "a.txt", false));
    let contents = temporary.path().join("local");
    std::fs::write(&contents, b"edit").unwrap();
    server.reply("/api/v4/file/info", file("root", "work", true));
    server.reply("/api/v4/file/info", file("a", "a.txt", false));
    server.error("/api/v4/file/upload", 40076);
    server.resolve(&file("a", "a.txt", false), &[]);
    let result = execute(
        store,
        Operation::Modify {
            id: base.id,
            content_version: base.content_version,
            metadata_version: base.metadata_version,
            name: None,
            parent: None,
            contents: Some(contents),
        },
        Arc::default(),
    )
    .await
    .unwrap_err();
    assert_eq!(ProviderError::from_error(&result).code, "conflict");
    let requests = server.done();
    assert_eq!(requests[2].body["previous"], "v1");
    assert_eq!(requests[2].body["entity_type"], "version");
}

#[tokio::test]
async fn new_file_collision_never_adopts_or_overwrites_existing_content() {
    let server = Server::new().await;
    let temporary = tempfile::tempdir().unwrap();
    let store = store(temporary.path(), &server.origin);
    let contents = temporary.path().join("local");
    std::fs::write(&contents, b"edit").unwrap();
    server.reply("/api/v4/file/info", file("root", "work", true));
    server.error("/api/v4/file/upload", 40004);
    server.reply("/api/v4/file/info", file("other", "a.txt", false));
    let result = execute(
        store,
        Operation::Create {
            request_id: "stable-template-id".into(),
            parent: ROOT.into(),
            name: "a.txt".into(),
            folder: false,
            contents: Some(contents),
        },
        Arc::default(),
    )
    .await
    .unwrap_err();
    let error = ProviderError::from_error(&result);
    assert_eq!(error.code, "collision");
    assert_eq!(error.item.unwrap().remote_id, "other");
    let requests = server.done();
    assert!(requests[1].body.get("entity_type").is_none());
    assert!(requests[1].body.get("previous").is_none());
}

#[tokio::test]
async fn rotated_credentials_are_durable_before_the_authenticated_request() {
    let server = Server::new().await;
    let temporary = tempfile::tempdir().unwrap();
    for fail_persist in [false, true] {
        let store = store(temporary.path(), &server.origin);
        let config_path = store.directory.join("config.json");
        let mut config = store.config().unwrap();
        config.credentials.access_expires = Some("2000-01-01T00:00:00Z".into());
        store.save_config(&config).unwrap();
        server.reply(
            "/api/v4/session/token/refresh",
            json!({
                "access_token": TOKEN, "refresh_token": "rotated-refresh",
                "access_expires": "2999-01-01T00:00:00Z", "refresh_expires": "2999-01-01T00:00:00Z",
            }),
        );
        if fail_persist {
            let path = config_path.clone();
            server
                .state
                .replies
                .lock()
                .unwrap()
                .back_mut()
                .unwrap()
                .action = Some(Box::new(move || {
                std::fs::remove_file(&path).unwrap();
                std::fs::create_dir(&path).unwrap();
            }));
        } else {
            server.reply("/api/v4/file/info", file("root", "work", true));
        }

        let result = execute(
            store,
            Operation::Item { id: ROOT.into() },
            Arc::<OperationControl>::default(),
        )
        .await;
        if fail_persist {
            assert!(
                result
                    .unwrap_err()
                    .to_string()
                    .contains("persist refreshed credentials")
            );
        } else {
            result.unwrap();
            let config: DriveConfig = crate::store::read_json(&config_path).unwrap();
            assert_eq!(config.credentials.refresh_token, "rotated-refresh");
        }
    }
    let requests = server.done();
    assert_eq!(requests.len(), 3);
    assert_eq!(requests[1].authorization, format!("Bearer {TOKEN}"));
}

#[tokio::test]
async fn successful_create_uses_windows_metadata_acknowledgement_without_readback() {
    let server = Server::new().await;
    let temporary = tempfile::tempdir().unwrap();
    {
        let store = store(temporary.path(), &server.origin);
        let state_path = store.directory.join("state.json");
        let contents = temporary.path().join("local");
        std::fs::write(&contents, b"edit").unwrap();
        server.reply("/api/v4/file/info", file("root", "work", true));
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
        server.reply("/api/v4/file/info", file("created", "a.txt", false));
        let result = execute(
            store,
            Operation::Create {
                request_id: "template".into(),
                parent: ROOT.into(),
                name: "a.txt".into(),
                folder: false,
                contents: Some(contents),
            },
            Arc::default(),
        )
        .await;
        let state: Snapshot = crate::store::read_json(&state_path).unwrap();
        assert_eq!(result.unwrap()["id"], "0:created");
        assert!(state.creates.values().next().unwrap().complete);
    }
    let requests = server.done();
    assert_eq!(requests[2].bytes, b"edit");
    assert_eq!(requests.len(), 4);
    assert!(
        requests
            .iter()
            .all(|request| request.path != "/api/v4/file/url")
    );
}

#[tokio::test]
async fn non_recursive_directory_delete_is_rejected_if_remote_children_remain() {
    let server = Server::new().await;
    let temporary = tempfile::tempdir().unwrap();
    let store = store(temporary.path(), &server.origin);
    let folder = file("folder", "folder", true);
    let (_, base) = seed(&store, &folder);
    server.reply("/api/v4/file/info", file("root", "work", true));
    server.reply("/api/v4/file/info", folder);
    server.reply("/api/v4/file", listing(vec![file("child", "child", false)]));
    let error = execute(
        store,
        Operation::Delete {
            id: base.id,
            content_version: base.content_version,
            metadata_version: base.metadata_version,
            recursive: false,
        },
        Arc::default(),
    )
    .await
    .unwrap_err();
    assert_eq!(
        ProviderError::from_error(&error).code,
        "directory_not_empty"
    );
    assert_eq!(server.done().len(), 3);
}

#[tokio::test]
async fn deleted_root_does_not_rebind_the_domain_to_trash() {
    let server = Server::new().await;
    let temporary = tempfile::tempdir().unwrap();
    let store = store(temporary.path(), &server.origin);
    let (anchor, _) = seed(&store, &file("a", "a.txt", false));
    let state_path = store.directory.join("state.json");
    let before = std::fs::read(&state_path).unwrap();
    let mut root = file("root", "work", true);
    root.path = "cloudreve://trash/deleted".into();
    server.reply("/api/v4/file/info", root);
    assert!(
        execute(
            store,
            Operation::Changes {
                container: WORKING_SET.into(),
                anchor
            },
            Arc::default()
        )
        .await
        .is_err()
    );
    assert_eq!(before, std::fs::read(state_path).unwrap());
    assert_eq!(server.done().len(), 1);
}

#[tokio::test]
async fn zero_byte_file_sends_an_upload_chunk_and_hydrates_without_entity_download() {
    let server = Server::new().await;
    let temporary = tempfile::tempdir().unwrap();
    let store = store(temporary.path(), &server.origin);
    let id = store.config().unwrap().id;
    let contents = temporary.path().join("empty-source");
    std::fs::write(&contents, b"").unwrap();
    let mut empty = file("empty", "empty.txt", false);
    empty.size = 0;
    server.reply("/api/v4/file/info", file("root", "work", true));
    server.reply(
        "/api/v4/file/upload",
        cloudreve_api::models::explorer::UploadCredential {
            session_id: "empty".into(),
            expires: 9_999_999_999,
            chunk_size: 4,
            ..Default::default()
        },
    );
    server.reply("/api/v4/file/upload/empty/0", Value::Null);
    server.reply("/api/v4/file/info", empty.clone());
    let item = execute(
        store,
        Operation::Create {
            request_id: "empty-template".into(),
            parent: ROOT.into(),
            name: "empty.txt".into(),
            folder: false,
            contents: Some(contents),
        },
        Arc::default(),
    )
    .await
    .unwrap();
    assert_eq!(item["id"], "0:empty");
    server.reply("/api/v4/file/info", empty);
    let store = DomainStore::open(temporary.path(), &id, &CancellationToken::new()).unwrap();
    let destination = temporary.path().join("empty-download");
    execute(
        store,
        Operation::Fetch {
            id: "0:empty".into(),
            version: None,
            destination: destination.clone(),
        },
        Arc::default(),
    )
    .await
    .unwrap();
    assert_eq!(std::fs::read(destination).unwrap(), b"");
    let requests = server.done();
    assert_eq!(requests.len(), 5);
    assert!(requests[2].bytes.is_empty());
}

#[test]
fn swift_abi_cancellation_returns_a_single_owned_error_response() {
    use crate::ffi::{crfp_begin, crfp_call, crfp_cancel, crfp_end, crfp_free};
    use std::ffi::{CStr, CString};
    let temporary = tempfile::tempdir().unwrap();
    let id = CString::new(uuid::Uuid::new_v4().to_string()).unwrap();
    let request = CString::new(
        json!({
            "request_id": id.to_str().unwrap(), "storage_path": temporary.path(),
            "domain_id": uuid::Uuid::new_v4().to_string(), "operation": { "kind": "anchor" },
        })
        .to_string(),
    )
    .unwrap();
    unsafe {
        assert!(crfp_begin(id.as_ptr()));
        crfp_cancel(id.as_ptr());
        let response = crfp_call(request.as_ptr());
        assert!(!response.is_null());
        let value: Value = serde_json::from_slice(CStr::from_ptr(response).to_bytes()).unwrap();
        crfp_free(response);
        crfp_end(id.as_ptr());
        assert_eq!(value["error"]["code"], "cancelled");
        assert!(value.get("value").is_none());
    }
}

#[test]
fn downloads_keep_to_the_limit_of_their_drive() {
    use crate::backend::DownloadSlot;
    let directory = tempfile::tempdir().unwrap();
    let limit = |count| {
        let config = DriveConfig { max_downloads: count, ..Default::default() };
        std::fs::write(directory.path().join("config.json"), serde_json::to_vec(&config).unwrap()).unwrap();
    };
    let take = || DownloadSlot::take(directory.path());

    limit(None);
    let running: Vec<_> = std::iter::from_fn(take).take(20).collect();
    assert_eq!(running.len(), 8);
    limit(Some(1000));
    let more: Vec<_> = std::iter::from_fn(take).take(20).collect();
    assert_eq!(more.len(), 8);
    limit(Some(1));
    drop(more);
    assert!(take().is_none());
    drop(running);
    assert!(take().is_some());
}

#[tokio::test]
async fn used_storage_is_read_while_the_drive_is_busy() {
    let server = Server::new().await;
    let temporary = tempfile::tempdir().unwrap();
    let store = store(temporary.path(), &server.origin);
    let mut config = store.config().unwrap();
    let reading = crate::backend::capacity(temporary.path().into(), config.id.clone(), CancellationToken::new());
    server.reply("/api/v4/user/capacity", json!({"total": 4i64 << 30, "used": 1i64 << 30}));
    let capacity = reading.await.unwrap();
    assert_eq!((capacity.used, capacity.total), (1i64 << 30, 4i64 << 30));
    assert_eq!(capacity.label, "1.0 GB / 4.0 GB (25.0%)");

    // Renewing the login needs the lock
    let cancelled = CancellationToken::new();
    cancelled.cancel();
    config.credentials.access_expires = Some("2000-01-01T00:00:00Z".into());
    store.save_config(&config).unwrap();
    assert!(crate::backend::capacity(temporary.path().into(), config.id, cancelled).await.is_err());
    server.done();
}
