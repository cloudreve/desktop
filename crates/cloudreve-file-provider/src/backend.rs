use crate::{
    ffi::OperationControl,
    model::{Item, MutationPhase, Operation, ProviderError, ROOT, WORKING_SET, validate_name},
    store::{CreateRecord, DomainStore, Snapshot, atomic_write, read_json},
};
use anyhow::{Context, Result, ensure};
use cloudreve_api::{
    Client, ClientConfig,
    api::{
        ExplorerApi,
        explorer::{ExplorerApiExt, FileEventSubscription, FileEventsApi},
        user::UserApi,
    },
    error::ApiError,
    models::{explorer::*, uri::CrUri, user::Token},
};
use cloudreve_sync::{
    Credentials, DriveConfig,
    drive::ignore::{IgnoreMatcher, is_ignore_file},
    drive::web::view_online_url,
    drive::types::{CapacitySummary, SyncMode},
    inventory::InventoryDb,
    uploader::{UploadParams, Uploader, UploaderConfig},
};
use futures::StreamExt;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeMap, BTreeSet, HashMap, VecDeque},
    path::{Path, PathBuf},
    sync::{Arc, Mutex, atomic::Ordering},
};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio_util::sync::CancellationToken;

mod mutations;
mod conflicts;

pub async fn execute(
    mut store: DomainStore,
    operation: Operation,
    control: Arc<OperationControl>,
) -> Result<Value> {
    if let Operation::Thumbnail { id, destination } = &operation {
        return thumbnail(store, id, destination).await;
    }
    let mut _slot = None;
    if matches!(operation, Operation::Fetch { .. }) {
        let directory = store.directory.clone();
        _slot = DownloadSlot::take(&directory);
        if _slot.is_none() {
            drop(store);
            while _slot.is_none() && !control.cancel.is_cancelled() {
                tokio::time::sleep(std::time::Duration::from_millis(100)).await;
                _slot = DownloadSlot::take(&directory);
            }
            store = reopen(&directory, &control)?;
        }
    }
    let mut session = Session::open(store, control.clone()).await?;
    let ignore_changed = session.touches_ignore_file(&operation);
    let finish = |mut value: Value| {
        if ignore_changed && let Value::Object(value) = &mut value {
            value.insert("ignore_changed".into(), true.into());
        }
        value
    };
    let state_path = session.store.directory.join("state.json");
    if let Operation::Fetch { id, version, destination } = &operation
        && let Some(item) = session.state.items.get(id).cloned()
        && version.as_ref().is_none_or(|version| version == &item.content_version)
    {
        let client = unlocked_client(&session.config, &session.client).await?;
        let directory = session.store.directory.clone();
        // Unlocks the drive, so that several files can be downloaded at once
        drop(session);
        if let Some(download) = unchanged_download(&client, item, destination).await {
            return download.finish(&control, &state_path).await.map(finish);
        }
        session = Session::open(reopen(&directory, &control)?, control.clone()).await?;
    }
    let result = session.run(operation).await;
    // Never publish an anchor whose journal is only in memory.
    let value = match (result, session.store.save_state(&session.state)) {
        (result, Ok(())) => result?,
        (Ok(_), Err(error)) => return Err(error),
        (Err(error), Err(persist)) => {
            let mut error = ProviderError::from_error(&error);
            error
                .message
                .push_str(&format!(". Cannot persist recovery state: {persist:#}"));
            return Err(error.into());
        }
    };
    if let Some(download) = session.download.take() {
        drop(session);
        return download.finish(&control, &state_path).await.map(finish);
    }
    Ok(finish(value))
}

async fn client_for(
    store: &DomainStore,
    client_id: Option<&str>,
) -> Result<(DriveConfig, Arc<Client>)> {
    let config = store
        .config()
        .map_err(|e| ProviderError::new("not_authenticated", e.to_string()))?;
    ensure!(
        config.enabled,
        ProviderError::new("not_authenticated", "This drive is disconnected")
    );
    let mut client = Client::new(
        ClientConfig::new(&config.instance_url)
            .with_client_id(client_id.unwrap_or(&config.id))
            .with_user_agent(cloudreve_sync::USER_AGENT),
    );
    client
        .set_tokens_with_expiry(&Token {
            access_token: config.credentials.access_token.clone().unwrap_or_default(),
            refresh_token: config.credentials.refresh_token.clone(),
            access_expires: config
                .credentials
                .access_expires
                .clone()
                .unwrap_or_default(),
            refresh_expires: config.credentials.refresh_expires.clone(),
        })
        .await?;
    let config_path = store.directory.join("config.json");
    let initial_config = config.clone();
    // The domain lock is held for the complete operation, including token rotation.
    client.set_on_credential_refreshed(Arc::new(move |token| {
        let path = config_path.clone();
        let mut config = initial_config.clone();
        Box::pin(async move {
            config.credentials = Credentials {
                access_token: Some(token.access_token),
                access_expires: Some(token.access_expires),
                refresh_token: token.refresh_token,
                refresh_expires: token.refresh_expires,
            };
            atomic_write(&path, &config).map_err(|e| {
                ApiError::Other(format!("Cannot persist refreshed credentials: {e:#}"))
            })
        })
    }));
    Ok((config, Arc::new(client)))
}

#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
pub(crate) async fn subscribe(
    store: &DomainStore,
    client_id: &str,
) -> Result<(FileEventSubscription, String)> {
    let (config, client) = client_for(store, Some(client_id)).await?;
    let state = store.state()?;
    let uri = state
        .items
        .get(ROOT)
        .map_or(config.remote_path.as_str(), |root| &root.uri);
    match client.subscribe_file_events(uri).await {
        Ok(subscription) => Ok((subscription, uri.into())),
        Err(ApiError::SseNotUpgraded {
            code: 404 | 40016, ..
        }) if state.items.contains_key(ROOT) => {
            // A disconnected sync root may itself have moved. Resolve its stable
            // identity rather than repeatedly subscribing to an obsolete path.
            let root = &state.items[ROOT];
            let current = client
                .get_file_info(&GetFileInfoService {
                    id: Some(root.remote_id.clone()),
                    ..Default::default()
                })
                .await?;
            ensure!(
                current.id == root.remote_id
                    && current.file_type == 1
                    && CrUri::new(&current.path)?.fs() == "my",
                "Sync root is no longer available"
            );
            Ok((
                client.subscribe_file_events(&current.path).await?,
                current.path,
            ))
        }
        Err(error) => Err(error.into()),
    }
}

pub(crate) async fn reconcile(store: DomainStore, control: Arc<OperationControl>) -> Result<()> {
    let mut session = Session::open(store, control).await?;
    let before = session.state.items.clone();
    session.refresh().await?;
    session.store.save_state(&session.state)?;
    session.record_deletions(&before)
}

fn reopen(directory: &Path, control: &OperationControl) -> Result<DomainStore> {
    let root = directory.parent().context("Missing storage directory")?;
    let domain = directory.file_name().and_then(|name| name.to_str()).context("Invalid domain identifier")?;
    DomainStore::open(root, domain, &control.cancel)
}

/// Keeps to the drive's limit of downloads at once, until it is dropped.
pub(crate) struct DownloadSlot(PathBuf);

static DOWNLOADS: Mutex<BTreeMap<PathBuf, usize>> = Mutex::new(BTreeMap::new());

impl DownloadSlot {
    pub(crate) fn take(directory: &Path) -> Option<Self> {
        let limit = read_json::<DriveConfig>(&directory.join("config.json"))
            .map_or(1, |config| config.max_downloads());
        let mut downloads = DOWNLOADS.lock().unwrap_or_else(|error| error.into_inner());
        let running = downloads.entry(directory.into()).or_default();
        if *running >= limit {
            return None;
        }
        *running += 1;
        Some(Self(directory.into()))
    }
}

impl Drop for DownloadSlot {
    fn drop(&mut self) {
        let mut downloads = DOWNLOADS.lock().unwrap_or_else(|error| error.into_inner());
        if let Some(running) = downloads.get_mut(&self.0) {
            *running -= 1;
        }
    }
}

/// The server may have to make the preview first, so the drive is only locked to renew the login.
async fn thumbnail(store: DomainStore, id: &str, destination: &Path) -> Result<Value> {
    let item = store.state()?.items.get(id).cloned()
        .ok_or_else(|| ProviderError::new("no_such_item", "Item no longer exists"))?;
    if item.folder {
        return Ok(json!({}));
    }
    let (config, client) = client_for(&store, None).await?;
    let client = unlocked_client(&config, &client).await?;
    drop(store);
    let url = match client.get_file_thumb(&item.uri, None).await {
        Ok(thumb) => thumb.url,
        Err(ApiError::ApiError { .. }) => return Ok(json!({})),
        Err(error) => return Err(error.into()),
    };
    let image = download_client()?.get(&url).send().await?.error_for_status()?.bytes().await?;
    tokio::fs::write(destination, &image).await?;
    Ok(json!({}))
}

pub(crate) async fn capacity(root: PathBuf, domain: String, cancel: CancellationToken) -> Result<CapacitySummary> {
    let config: DriveConfig = read_json(&root.join(&domain).join("config.json"))?;
    let credentials = &config.credentials;
    let valid = credentials.access_expires.as_deref()
        .and_then(|expires| chrono::DateTime::parse_from_rfc3339(expires).ok())
        .is_some_and(|expires| expires > chrono::Utc::now() + chrono::Duration::minutes(1));
    let client = match &credentials.access_token {
        Some(token) if valid => token_client(&config, token.clone()).await?,
        _ => {
            let store = tokio::task::spawn_blocking(move || DomainStore::open(&root, &domain, &cancel)).await??;
            let (config, client) = client_for(&store, None).await?;
            unlocked_client(&config, &client).await?
        }
    };
    Ok(client.get_user_capacity().await?.into())
}

/// For requests while the drive is not locked. It cannot renew the login, because that would race
/// with the locked operations.
async fn unlocked_client(config: &DriveConfig, client: &Client) -> Result<Client> {
    token_client(config, client.get_access_token().await?).await
}

async fn token_client(config: &DriveConfig, access_token: String) -> Result<Client> {
    let client = Client::new(
        ClientConfig::new(&config.instance_url)
            .with_client_id(&config.id)
            .with_user_agent(cloudreve_sync::USER_AGENT),
    );
    client
        .set_tokens_with_expiry(&Token {
            access_token,
            refresh_token: String::new(),
            access_expires: "2999-01-01T00:00:00Z".into(),
            refresh_expires: "2999-01-01T00:00:00Z".into(),
        })
        .await?;
    Ok(client)
}

/// Nothing if the file is not as we know it, or on any error: the locked way handles those.
async fn unchanged_download(client: &Client, item: Item, destination: &Path) -> Option<Download> {
    let file = client
        .get_file_info(&GetFileInfoService { id: Some(item.remote_id.clone()), ..Default::default() })
        .await
        .ok()?;
    let unchanged = !item.folder
        && file.file_type == 0
        && file.id == item.remote_id
        && file.path == item.uri
        && file.size == item.size
        && !item.content_version.is_empty()
        && file.primary_entity.as_ref() == Some(&item.content_version);
    if !unchanged {
        return None;
    }
    Download::prepare(client, item, destination.into()).await.ok()
}

impl Download {
    async fn prepare(client: &Client, item: Item, destination: PathBuf) -> Result<Self> {
        let url = if item.size > 0 { Some(content_url(client, &item).await?) } else { None };
        Ok(Self { item, url, destination })
    }

    async fn finish(self, control: &OperationControl, state_path: &Path) -> Result<Value> {
        self.run(control).await?;
        // It may have been renamed or moved meanwhile, and macOS applies what we return
        let current = read_json::<Snapshot>(state_path).ok()
            .and_then(|mut state| state.items.remove(&self.item.id))
            .filter(|current| current.content_version == self.item.content_version);
        Ok(serde_json::to_value(current.unwrap_or(self.item))?)
    }

    async fn run(&self, control: &OperationControl) -> Result<()> {
        let temporary = tempfile::NamedTempFile::new_in(
            self.destination.parent().context("Missing download directory")?,
        )?;
        let mut output = tokio::fs::File::from_std(temporary.reopen()?);
        let size = self.item.size as u64;
        let mut length = 0u64;
        control.total.store(size, Ordering::Relaxed);
        if let Some(url) = &self.url {
            let mut stream = download_client()?.get(url).send().await?.error_for_status()?.bytes_stream();
            while let Some(chunk) = stream.next().await {
                let chunk = chunk?;
                length += chunk.len() as u64;
                ensure!(length <= size, "Download exceeds the pinned version's size");
                output.write_all(&chunk).await?;
                control.completed.store(length, Ordering::Relaxed);
            }
        }
        ensure!(length == size, "Incomplete download");
        output.sync_all().await?;
        drop(output);
        temporary
            .persist_noclobber(&self.destination)
            .map_err(|e| e.error)?;
        Ok(())
    }
}

async fn content_url(client: &Client, item: &Item) -> Result<String> {
    let urls = client
        .get_file_url(&FileURLService {
            uris: vec![item.uri.clone()],
            entity: Some(item.content_version.clone()),
            no_cache: Some(true),
            ..Default::default()
        })
        .await?;
    ensure!(
        urls.urls.len() == 1,
        "Server did not return exactly one download URL"
    );
    Ok(urls.urls[0].url.clone())
}

fn download_client() -> Result<reqwest::Client> {
    Ok(reqwest::Client::builder()
        .connect_timeout(std::time::Duration::from_secs(30))
        .read_timeout(std::time::Duration::from_secs(60))
        .build()?)
}

pub(crate) async fn apply_events(
    store: DomainStore,
    events: Vec<FileEventData>,
    control: Arc<OperationControl>,
) -> Result<bool> {
    let mut session = Session::open(store, control).await?;
    let before = session.state.items.clone();
    let previous_scope = before.get(ROOT).map(|item| item.uri.clone());
    session.apply_events(events).await?;
    let scope_changed =
        previous_scope != session.state.items.get(ROOT).map(|item| item.uri.clone());
    session.store.save_state(&session.state)?;
    session.record_deletions(&before)?;
    Ok(scope_changed)
}

struct Session {
    store: DomainStore,
    state: Snapshot,
    config: DriveConfig,
    client: Arc<Client>,
    control: Arc<OperationControl>,
    download: Option<Download>,
}

struct Download {
    item: Item,
    url: Option<String>,
    destination: PathBuf,
}

impl Session {
    async fn open(store: DomainStore, control: Arc<OperationControl>) -> Result<Self> {
        let (config, client) = client_for(&store, None).await?;
        let mut state = store.state()?;
        state.upgrade_directory_population();
        if state.keep_downloaded != config.disable_virtual_files {
            state.keep_downloaded = config.disable_virtual_files;
            let items = state.items.clone();
            state.replace(items);
        }
        Ok(Self {
            store,
            state,
            config,
            client,
            control,
            download: None,
        })
    }

    /// Rules are read from the files on disk, like on Windows. The drive's own patterns only count
    /// for new items: macOS deletes the cloud copy of a synchronized item that we exclude.
    fn ignore_matcher(&self, new_item: bool) -> Result<Option<IgnoreMatcher>> {
        let Some(root) = self.control.local_root.get().cloned() else {
            return Ok(None);
        };
        Ok(Some(if new_item {
            IgnoreMatcher::new(&self.config.ignore_patterns, root)?
        } else {
            IgnoreMatcher::empty(root)
        }))
    }

    fn local_path(&self, uri: &str) -> Result<Option<PathBuf>> {
        let (Some(local), Some(root)) = (self.control.local_root.get(), self.state.items.get(ROOT))
        else {
            return Ok(None);
        };
        let depth = CrUri::new(&root.uri)?.elements().len();
        let elements = CrUri::new(uri)?.elements();
        Ok(Some(local.join(elements.iter().skip(depth).collect::<PathBuf>())))
    }

    fn is_ignored(&self, uri: &str, folder: bool, new_item: bool) -> Result<bool> {
        let (Some(matcher), Some(path)) = (self.ignore_matcher(new_item)?, self.local_path(uri)?)
        else {
            return Ok(false);
        };
        Ok(matcher.is_match_as(&path, folder))
    }

    fn touches_ignore_file(&self, operation: &Operation) -> bool {
        let is_ignore = |name: &str| is_ignore_file(Path::new(name));
        let known = |id: &str| {
            self.state.items.get(id).is_some_and(|item| !item.folder && is_ignore(&item.name))
        };
        match operation {
            Operation::Create { name, folder, .. } => !folder && is_ignore(name),
            Operation::Modify { id, name, .. } => {
                known(id) || name.as_deref().is_some_and(is_ignore)
            }
            Operation::Delete { id, .. } => known(id),
            // macOS only excludes a file once it is downloaded
            Operation::Fetch { id, .. } => known(id) || self.state.items.get(id)
                .is_some_and(|item| self.is_ignored(&item.uri, false, false).unwrap_or(false)),
            _ => false,
        }
    }

    fn ignored_items(&self) -> Result<Vec<String>> {
        let Some(matcher) = self.ignore_matcher(false)? else {
            return Ok(Vec::new());
        };
        let mut children: HashMap<&str, Vec<&Item>> = HashMap::new();
        for item in self.state.items.values().filter(|item| item.id != ROOT) {
            children.entry(&item.parent_id).or_default().push(item);
        }
        let mut ignored = Vec::new();
        let mut folders = vec![ROOT];
        while let Some(id) = folders.pop() {
            for item in children.remove(id).unwrap_or_default() {
                let Some(path) = self.local_path(&item.uri)? else {
                    continue;
                };
                if matcher.is_match_as(&path, item.folder) {
                    ignored.push(item.id.clone());
                } else if item.folder {
                    folders.push(&item.id);
                }
            }
        }
        Ok(ignored)
    }

    fn record_deletions(&self, before: &BTreeMap<String, Item>) -> Result<()> {
        for item in before.values().filter(|item| {
            !self.state.items.contains_key(&item.id)
                && self.state.items.contains_key(&item.parent_id)
        }) {
            crate::activity::record_deletion(
                &self.store.directory,
                &self.config.id,
                &CrUri::new(&item.uri)?.path(),
            )?;
        }
        Ok(())
    }

    async fn ensure_cache(&mut self) -> Result<()> {
        if !self.state.initialized || self.state.needs_reconcile {
            self.refresh().await?;
        }
        Ok(())
    }

    async fn run(&mut self, operation: Operation) -> Result<Value> {
        match operation {
            Operation::Thumbnail { .. } => unreachable!("execute() handles it without a session"),
            Operation::Anchor => Ok(json!({ "anchor": self.state.anchor() })),
            Operation::ConflictStatus { id } => {
                ensure!(self.state.conflicts.get(&id).is_some_and(|record| record.resolved.is_none()),
                    ProviderError::new("no_such_item", "This conflict is no longer pending"));
                Ok(json!({}))
            }
            Operation::ChooseConflict { id, conflict_id, choice } => {
                let record = self.state.conflicts.get_mut(&id)
                    .context("This conflict is no longer available")?;
                ensure!(record.id == conflict_id && record.resolved.is_none(), "Conflict changed; refresh before resolving");
                record.choice = Some(choice);
                Ok(json!({}))
            }
            Operation::Reconcile => {
                self.state.needs_reconcile = true;
                self.refresh().await?;
                Ok(json!({ "retry_ids": [], "domain_wide": true }))
            }
            Operation::IgnoredItems => {
                Ok(json!({ "retry_ids": self.ignored_items()?, "domain_wide": false }))
            }
            Operation::SyncItems { ids, parents } => self.sync_items(ids, parents).await,
            Operation::Enumerate { container } => {
                if container == WORKING_SET {
                    self.ensure_cache().await?;
                } else {
                    let reconcile = !self.state.initialized || self.state.needs_reconcile;
                    if reconcile || !self.state.enumerated_directories.contains(&container) {
                        self.refresh_directories(Some(&container), reconcile)
                            .await?;
                    }
                }
                let items: Vec<_> = self
                    .state
                    .items
                    .values()
                    .filter(|item| {
                        if container == WORKING_SET {
                            item.id != ROOT
                        } else {
                            item.id != ROOT
                                && (item.parent_id == container
                                    || (item.id == container && !item.folder))
                        }
                    })
                    .collect();
                if container != WORKING_SET && !self.state.items.contains_key(&container) {
                    return Err(
                        ProviderError::new("no_such_item", "Container no longer exists").into(),
                    );
                }
                Ok(json!({ "items": items, "anchor": self.state.anchor() }))
            }
            Operation::Changes { container, anchor } => {
                // Reject unknown anchors before doing an expensive remote scan.
                self.state.changes(&container, &anchor)?;
                self.ensure_cache().await?;
                Ok(serde_json::to_value(
                    self.state.changes(&container, &anchor)?,
                )?)
            }
            Operation::Item { id } => Ok(serde_json::to_value(self.resolve(&id).await?)?),
            Operation::WebUrl { id } => {
                let item = self.state.items.get(&id).ok_or_else(|| {
                    ProviderError::new("no_such_item", "The item has not been synchronized")
                })?;
                let folder = if item.folder {
                    item.uri.clone()
                } else {
                    CrUri::new(&item.uri)?.parent()?.to_string()
                };
                let url = view_online_url(
                    &folder,
                    (!item.folder).then_some(item.uri.as_str()),
                    &self.config,
                )?;
                Ok(json!({ "url": url }))
            }
            Operation::Fetch {
                id,
                version,
                destination,
            } => {
                let item = self.resolve(&id).await?;
                ensure!(
                    !item.folder,
                    ProviderError::new("unsupported", "Folders have no downloadable content")
                );
                ensure!(
                    !item.content_version.is_empty(),
                    "Server did not provide a content version"
                );
                if version
                    .as_ref()
                    .is_some_and(|version| version != &item.content_version)
                {
                    return Err(ProviderError::new(
                        "version_unavailable",
                        "Requested content version is no longer current",
                    )
                    .into());
                }
                self.download = Some(Download::prepare(&self.client, item, destination).await?);
                Ok(json!({}))
            }
            Operation::Create {
                request_id,
                parent,
                name,
                folder,
                contents,
            } => {
                self.create(&request_id, &parent, &name, folder, contents.as_deref())
                    .await
            }
            Operation::Modify {
                id,
                content_version,
                metadata_version,
                name,
                parent,
                contents,
            } => {
                let cancel = self.control.cancel.clone();
                let mut item = tokio::select! {
                    biased;
                    _ = cancel.cancelled() => return Err(ProviderError::new("cancelled", "Operation cancelled").into()),
                    item = self.resolve(&id) => item?,
                };
                ensure!(
                    id != ROOT,
                    ProviderError::new("permission", "Cannot modify the sync root")
                );
                let parent_uri = match parent.as_deref().and_then(|id| self.state.items.get(id)) {
                    Some(parent) => parent.uri.clone(),
                    None => CrUri::new(&item.uri)?.parent()?.to_string(),
                };
                let uri = CrUri::new(&parent_uri)?
                    .join(&[name.as_deref().unwrap_or(&item.name)])
                    .to_string();
                // macOS downloads the item if needed, and then asks us to delete the cloud copy.
                ensure!(!self.is_ignored(&uri, item.folder, false)?, excluded());
                if contents.is_none()
                    && name.as_deref().is_none_or(|name| name == item.name)
                    && parent.as_deref().is_none_or(|parent| parent == item.parent_id)
                    && !self.state.mutations.contains_key(&id)
                {
                    return Ok(serde_json::to_value(item)?);
                }
                if name.as_deref().is_none_or(|name| name == item.name)
                    && parent.as_deref().is_none_or(|parent| parent == item.parent_id) && !item.folder
                    && !self.state.mutations.contains_key(&id)
                    && let Some(contents) = contents.as_deref()
                {
                    return self.modify_content(item, &content_version, &metadata_version, contents).await;
                }
                ensure!(
                    self.state.conflicts.get(&id).is_none_or(|record| record.resolved.is_some()),
                    ProviderError::new("conflict", "Resolve the content conflict before applying additional metadata changes")
                );
                if usize::from(name.is_some())
                    + usize::from(parent.is_some())
                    + usize::from(contents.is_some())
                    > 1
                    || self.state.mutations.contains_key(&id)
                {
                    return self
                        .modify_compound(
                            item,
                            &content_version,
                            &metadata_version,
                            name,
                            parent,
                            contents,
                        )
                        .await;
                }
                item.check_version(&content_version, &metadata_version).map_err(|error| {
                    if contents.is_none() {
                        ProviderError::new("metadata_changed", "Remote metadata changed; retry this operation after refreshing Finder").into()
                    } else { error }
                })?;
                let rename = name.as_deref().filter(|name| *name != item.name);
                let reparent = parent.as_deref().filter(|parent| *parent != item.parent_id);
                if let Some(name) = rename {
                    validate_name(name)?;
                    if let Err(error) = self
                        .client
                        .rename_file(&RenameFileService {
                            uri: item.uri.clone(),
                            new_name: name.into(),
                        })
                        .await
                    {
                        let destination =
                            CrUri::new(&item.uri)?.parent()?.join(&[name]).to_string();
                        return Err(self
                            .mutation_error(error, &destination, &item.parent_id)
                            .await);
                    }
                } else if let Some(parent) = reparent {
                    let target = self.resolve(parent).await?;
                    ensure!(
                        target.folder,
                        ProviderError::new("unsupported", "Destination is not a folder")
                    );
                    ensure!(
                        !within(&item.uri, &target.uri)?,
                        ProviderError::new("conflict", "Cannot move a folder into itself")
                    );
                    if let Err(error) = self
                        .client
                        .move_files(&MoveFileService {
                            uris: vec![item.uri.clone()],
                            dst: target.uri.clone(),
                            copy: Some(false),
                        })
                        .await
                    {
                        let destination = CrUri::new(&target.uri)?.join(&[&item.name]).to_string();
                        return Err(self.mutation_error(error, &destination, &target.id).await);
                    }
                } else if let Some(contents) = contents {
                    self.upload(&item, &contents).await?;
                }
                item = self.resolve(&id).await?;
                Ok(serde_json::to_value(item)?)
            }
            Operation::Delete {
                id,
                content_version,
                metadata_version,
                recursive,
            } => {
                ensure!(
                    id != ROOT,
                    ProviderError::new("permission", "Cannot delete the sync root")
                );
                let item = match self.resolve(&id).await {
                    Ok(item) => item,
                    Err(error) if ProviderError::from_error(&error).code == "no_such_item" => {
                        return Ok(json!({}));
                    }
                    Err(error) => return Err(error),
                };
                if item
                    .check_version(&content_version, &metadata_version)
                    .is_err()
                {
                    return Err(ProviderError::new(
                        "deletion_rejected",
                        "Remote item changed; deletion was rejected",
                    )
                    .with_item(item)
                    .into());
                }
                if item.folder && !recursive && !self.list(&item.uri).await?.is_empty() {
                    return Err(ProviderError::new(
                        "directory_not_empty",
                        "The folder is not empty",
                    )
                    .into());
                }
                let kept = self.is_ignored(&item.uri, item.folder, false)?;
                // Retain a server-side recovery path instead of permanently erasing content.
                self.client
                    .delete_files(&DeleteFileService {
                        uris: vec![item.uri.clone()],
                        unlink: Some(false),
                        skip_soft_delete: Some(false),
                    })
                    .await?;
                let mut items = self.state.items.clone();
                for child in descendant_ids(&items, &id) {
                    items.remove(&child);
                    self.state.mutations.remove(&child);
                    self.state.conflicts.remove(&child);
                    // An excluded item can be created again later, with the same request
                    self.state.creates.retain(|_, record| {
                        record.item.as_ref().is_none_or(|item| item.id != child)
                    });
                }
                self.state.replace(items);
                Ok(if kept { json!({ "kept_on_device": true }) } else { json!({}) })
            }
        }
    }

    async fn info(&self, id: Option<&str>, uri: Option<&str>) -> Result<FileResponse> {
        Ok(self
            .client
            .get_file_info(&GetFileInfoService {
                id: id.map(str::to_owned),
                uri: uri.map(str::to_owned),
                // Basic file-info responses do not load shares and omit `shared`.
                extended: Some(true),
                ..Default::default()
            })
            .await?)
    }

    async fn mutation_error(
        &self,
        error: ApiError,
        destination: &str,
        parent: &str,
    ) -> anyhow::Error {
        if matches!(error, ApiError::ApiError { code: 40004, .. }) {
            return match self
                .info(None, Some(destination))
                .await
                .and_then(|file| Item::from_remote(&file, parent.into(), false))
            {
                Ok(item) => {
                    ProviderError::new("collision", "An item already exists at the destination")
                        .with_item(item)
                        .into()
                }
                Err(error) => error,
            };
        }
        error.into()
    }

    async fn root(&self) -> Result<Item> {
        let file = if CrUri::new(&self.config.remote_path)?.elements().is_empty() {
            // /file/info deliberately rejects the filesystem root. The listing
            // response is the authoritative source of its identity and capabilities.
            self.client
                .list_files(&ListFileService {
                    uri: self.config.remote_path.clone(),
                    page_size: Some(1),
                    page: None,
                    order_by: None,
                    order_direction: None,
                    next_page_token: None,
                })
                .await?
                .parent
                .context("Server did not return the sync root")?
        } else if let Some(root) = self.state.items.get(ROOT) {
            self.info(Some(&root.remote_id), None).await?
        } else {
            self.info(None, Some(&self.config.remote_path)).await?
        };
        ensure!(file.file_type == 1, "The sync root is not a directory");
        ensure!(
            CrUri::new(&file.path)?.fs() == "my",
            ProviderError::new(
                "unsupported",
                "The selected sync root is no longer in the personal drive"
            )
        );
        if let Some(previous) = self.state.items.get(ROOT) {
            ensure!(
                file.id == previous.remote_id,
                "The sync root identity changed"
            );
        }
        let mut root = Item::from_remote(&file, ROOT.into(), true)?;
        root.name = self.config.name.clone();
        Ok(root)
    }

    async fn resolve(&mut self, id: &str) -> Result<Item> {
        let root = self.root().await?;
        if id == ROOT {
            self.cache_item(root.clone())?;
            return Ok(root);
        }
        let (item, ancestors) = self.lookup_item(id, &root, &mut BTreeMap::new()).await?;
        let mut items = self.state.items.clone();
        for ancestor in ancestors {
            cache_item(&mut items, ancestor)?;
        }
        cache_item(&mut items, item.clone())?;
        self.state.replace(items);
        Ok(self.state.items.get(id).cloned().unwrap_or(item))
    }

    async fn lookup_item(
        &self,
        id: &str,
        root: &Item,
        listings: &mut BTreeMap<String, Vec<FileResponse>>,
    ) -> Result<(Item, Vec<Item>)> {
        let (kind, remote_id) = id.split_once(':').context("Invalid item identifier")?;
        ensure!(
            matches!(kind, "0" | "1")
                && !remote_id.is_empty()
                && remote_id
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_'),
            "Invalid remote item identifier"
        );
        let file = self.lookup_remote_file(remote_id, root, listings).await?;
        ensure!(
            format!("{}:{}", file.file_type, file.id) == id,
            "Server returned a different item identity"
        );
        self.located_item(&file, root).await
    }

    async fn lookup_remote_file(
        &self,
        remote_id: &str,
        root: &Item,
        listings: &mut BTreeMap<String, Vec<FileResponse>>,
    ) -> Result<FileResponse> {
        let error = match self.info(Some(remote_id), None).await {
            Ok(file) => return Ok(file),
            Err(error) => error,
        };
        if !is_untyped_api_error(&error) {
            return Err(error);
        }
        let Some(known) = self.state.known_item(remote_id) else {
            return Err(error);
        };
        let mut current = known;
        let mut visited = BTreeSet::new();
        loop {
            ensure!(
                visited.insert(current.id.clone()) && current.id != ROOT,
                "Cannot confirm a missing item through its cached ancestry"
            );
            let parent = if current.parent_id == ROOT {
                root
            } else {
                self.state
                    .known_item(
                        current
                            .parent_id
                            .split_once(':')
                            .context("Invalid cached parent identity")?
                            .1,
                    )
                    .context("Cannot confirm disappearance without a known parent")?
            };
            let parent_uri = if parent.id == ROOT {
                root.uri.clone()
            } else if let Some(previous_root) = self.state.items.get(ROOT) {
                relocated_uri(&previous_root.uri, &root.uri, &parent.uri)?
            } else {
                return Err(error);
            };
            match self.listing_snapshot(&parent_uri, listings).await {
                Ok(files) => {
                    if let Some(file) = files.into_iter().find(|file| file.id == current.remote_id)
                    {
                        if current.id == known.id {
                            return Ok(file);
                        }
                        return Err(error.context(
                            "An ancestor still exists; disappearance could not be confirmed",
                        ));
                    }
                    // Some Cloudreve versions return code -1 with an empty message
                    // when traversing a deleted ID. A successful complete parent
                    // listing, not that generic error, establishes its disappearance.
                    tracing::debug!(
                        remote_id,
                        "Confirmed missing cached item after an untyped ID lookup error"
                    );
                    return Err(ProviderError::new(
                        "no_such_item",
                        "The cached item is absent from its parent directory",
                    )
                    .with_item(known.clone())
                    .into());
                }
                Err(parent_error)
                    if parent.id != ROOT
                        && (is_untyped_api_error(&parent_error)
                            || ProviderError::from_error(&parent_error).code == "no_such_item") =>
                {
                    current = parent;
                }
                Err(parent_error) => {
                    return Err(parent_error
                        .context("Cannot confirm disappearance from the parent directory"));
                }
            }
        }
    }

    async fn listing_snapshot(
        &self,
        uri: &str,
        listings: &mut BTreeMap<String, Vec<FileResponse>>,
    ) -> Result<Vec<FileResponse>> {
        let uri = canonical(uri)?;
        if let Some(files) = listings.get(&uri) {
            return Ok(files.clone());
        }
        let files = self.list(&uri).await?;
        for file in &files {
            validate_name(&file.name)?;
            ensure!(
                canonical(&CrUri::new(&file.path)?.parent()?.to_string())? == uri,
                "Parent listing changed during missing-item confirmation"
            );
        }
        listings.insert(uri, files.clone());
        Ok(files)
    }

    fn cache_item(&mut self, item: Item) -> Result<()> {
        let mut items = self.state.items.clone();
        cache_item(&mut items, item)?;
        self.state.replace(items);
        Ok(())
    }

    async fn located_item(&self, file: &FileResponse, root: &Item) -> Result<(Item, Vec<Item>)> {
        ensure!(
            within(&root.uri, &file.path)? && canonical(&root.uri)? != canonical(&file.path)?,
            ProviderError::new("no_such_item", "Item moved outside this drive")
        );
        let mut ancestors = Vec::new();
        let mut parent_uri = CrUri::new(&file.path)?.parent()?.to_string();
        while canonical(&parent_uri)? != canonical(&root.uri)? {
            ensure!(
                within(&root.uri, &parent_uri)?,
                "Parent escaped the sync root"
            );
            let parent = self.info(None, Some(&parent_uri)).await?;
            ensure!(
                parent.file_type == 1 && canonical(&parent.path)? == canonical(&parent_uri)?,
                "Parent changed during lookup"
            );
            ancestors.push(parent);
            ensure!(ancestors.len() < 256, "Directory hierarchy is too deep");
            parent_uri = CrUri::new(&parent_uri)?.parent()?.to_string();
        }
        let mut parent_id = ROOT.to_string();
        let mut parents = vec![root.clone()];
        for ancestor in ancestors.iter().rev() {
            let item = Item::from_remote(ancestor, parent_id, false)?;
            parent_id = item.id.clone();
            parents.push(item);
        }
        Ok((Item::from_remote(file, parent_id, false)?, parents))
    }

    async fn list(&self, uri: &str) -> Result<Vec<FileResponse>> {
        let mut files = Vec::new();
        let mut previous = None;
        let mut cursors = std::collections::BTreeSet::new();
        loop {
            let page = self
                .client
                .list_files_all(previous.as_ref(), uri, 200)
                .await?;
            let parent = page
                .res
                .parent
                .as_ref()
                .context("Server did not identify the listed directory")?;
            ensure!(
                parent.file_type == 1 && canonical(&parent.path)? == canonical(uri)?,
                "Server listed a different directory; refusing to infer deletions"
            );
            let cursor = (
                page.res.pagination.page,
                page.res.pagination.next_token.clone(),
            );
            ensure!(
                cursors.insert(cursor),
                "Server repeated a directory listing page"
            );
            ensure!(
                !page.res.recursion_limit_reached.unwrap_or(false),
                "Server truncated the listing"
            );
            files.extend(page.res.files.iter().cloned());
            if !page.more {
                return Ok(files);
            }
            previous = Some(page);
        }
    }

    async fn refresh(&mut self) -> Result<()> {
        self.refresh_directories(None, true).await
    }

    async fn sync_items(&mut self, ids: Vec<String>, parents: bool) -> Result<Value> {
        ensure!(!ids.is_empty(), ProviderError::new("unsupported", "Select at least one item to synchronize"));
        let mut targets = BTreeSet::new();
        for id in ids {
            let item = self.state.items.get(&id).ok_or_else(||
                ProviderError::new("no_such_item", "The selected item has no synchronized identity yet"))?;
            targets.insert(if parents { item.parent_id.clone() } else { item.id.clone() });
        }
        if targets.contains(ROOT) {
            self.state.needs_reconcile = true;
            self.refresh().await?;
            return Ok(json!({ "retry_ids": [], "domain_wide": true }));
        }
        let mut scope = BTreeSet::new();
        for id in targets {
            let item = self.state.items.get(&id).context("The selected item's parent is unknown")?;
            let mode = if item.folder { SyncMode::FullHierarchy } else { SyncMode::PathOnly };
            scope.insert(id.clone());
            if mode == SyncMode::FullHierarchy {
                scope.extend(descendant_ids(&self.state.items, &id));
            }
        }
        let directories = self.state.enumerated_directories.intersection(&scope).cloned().collect();
        self.refresh_items(directories, None, Some(&scope), false).await?;
        let retry_ids: Vec<_> = scope.into_iter()
            .filter(|id| self.state.items.contains_key(id)
                && self.state.conflicts.get(id).is_none_or(|record| record.resolved.is_some())
                && self.state.mutations.get(id).is_none_or(|record|
                    matches!(record.phase, MutationPhase::Committed | MutationPhase::RolledBack)))
            .collect();
        Ok(json!({ "retry_ids": retry_ids, "domain_wide": false }))
    }

    async fn refresh_directories(
        &mut self,
        requested: Option<&str>,
        reconcile: bool,
    ) -> Result<()> {
        let mut directories = if reconcile {
            self.state.enumerated_directories.clone()
        } else {
            BTreeSet::new()
        };
        if let Some(requested) = requested {
            directories.insert(requested.into());
        }
        self.refresh_items(directories, requested, None, reconcile).await
    }

    async fn refresh_items(
        &mut self,
        directories: BTreeSet<String>,
        requested: Option<&str>,
        scope: Option<&BTreeSet<String>>,
        reconcile: bool,
    ) -> Result<()> {
        let root = self.root().await?;
        let original = &self.state.items;
        let mut items = original.clone();
        cache_item(&mut items, root.clone())?;
        let mut observed = BTreeSet::from([ROOT.to_string()]);
        let mut populated = BTreeSet::new();
        let mut listed_children = BTreeSet::new();
        let mut listings = BTreeMap::new();
        for id in &directories {
            let folder = if id == ROOT {
                root.clone()
            } else {
                match self.lookup_item(id, &root, &mut listings).await {
                    Ok((item, ancestors)) => {
                        for ancestor in ancestors {
                            observed.insert(ancestor.id.clone());
                            cache_item(&mut items, ancestor)?;
                        }
                        cache_item(&mut items, item.clone())?;
                        item
                    }
                    Err(error)
                        if requested != Some(id.as_str())
                            && ProviderError::from_error(&error).code == "no_such_item" =>
                    {
                        items.remove(id);
                        observed.insert(id.clone());
                        continue;
                    }
                    Err(error) => return Err(error),
                }
            };
            observed.insert(folder.id.clone());
            if !folder.folder {
                continue;
            }
            for file in self.listing_snapshot(&folder.uri, &mut listings).await? {
                validate_name(&file.name)?;
                ensure!(
                    canonical(&CrUri::new(&file.path)?.parent()?.to_string())?
                        == canonical(&folder.uri)?,
                    "Directory changed during enumeration; retry required"
                );
                let mut item = Item::from_remote(&file, folder.id.clone(), false)?;
                ensure!(
                    listed_children.insert(item.id.clone()),
                    "Item moved between enumerated directories; retry required"
                );
                observed.insert(item.id.clone());
                if file
                    .metadata
                    .as_ref()
                    .is_some_and(|m| m.contains_key(metadata::UPLOAD_SESSION_ID))
                {
                    // An in-progress upload is not a deletion or a usable new version.
                    if let Some(previous) = items.get(&item.id) {
                        item = previous.clone();
                    } else {
                        continue;
                    }
                }
                cache_item(&mut items, item)?;
            }
            populated.insert(folder.id);
        }
        // Unlisted branches are unknown, not empty. Confirm only previously known
        // identities; this also preserves a child moved out of a deleted folder.
        for old in original.values().filter(|old| {
            !observed.contains(&old.id) && (
                scope.map_or(reconcile, |scope| scope.contains(&old.id))
                    || populated.contains(&old.parent_id)
            )
        }) {
            match self.lookup_item(&old.id, &root, &mut listings).await {
                Ok((item, ancestors)) => {
                    ensure!(
                        !populated.contains(&item.parent_id),
                        "A known item was missed by its directory listing; retry required"
                    );
                    for ancestor in ancestors {
                        cache_item(&mut items, ancestor)?;
                    }
                    cache_item(&mut items, item)?;
                }
                Err(error) if ProviderError::from_error(&error).code == "no_such_item" => {
                    items.remove(&old.id);
                }
                Err(error) => return Err(error),
            }
        }
        validate_parents(&items)?;
        self.state.replace(items);
        self.state.enumerated_directories.extend(populated);
        if scope.is_none() {
            self.state.initialized = true;
        }
        if reconcile {
            self.state.needs_reconcile = false;
        }
        Ok(())
    }

    async fn apply_events(&mut self, events: Vec<FileEventData>) -> Result<()> {
        if !self.state.initialized || self.state.needs_reconcile {
            return self.refresh().await;
        }
        let known: HashMap<_, _> = self
            .state
            .items
            .values()
            .map(|item| (item.remote_id.clone(), item.id.clone()))
            .collect();
        let populated_paths: BTreeSet<_> = self
            .state
            .enumerated_directories
            .iter()
            .filter_map(|id| self.state.items.get(id))
            .map(|item| canonical(&item.uri))
            .collect::<Result<_>>()?;
        let scope = &self
            .state
            .items
            .get(ROOT)
            .context("Cached sync root is missing")?
            .uri;
        let mut pending = VecDeque::new();
        let latest_events: BTreeMap<_, _> = events
            .into_iter()
            .map(|event| (event.file_id.clone(), event))
            .collect();
        for event in latest_events.into_values() {
            if event.event_type == FileEventType::Delete && !known.contains_key(&event.file_id) {
                continue;
            }
            if known.contains_key(&event.file_id)
                || relevant_event(&event, scope, &populated_paths)?
            {
                pending.push_back(event.file_id);
            }
        }
        if pending.is_empty() {
            return Ok(());
        }
        let root = self.root().await?;
        if self
            .state
            .items
            .get(ROOT)
            .is_none_or(|old| old.uri != root.uri)
        {
            return self.refresh().await;
        }
        let original = &self.state.items;
        let mut visited = BTreeSet::new();
        let mut listings = BTreeMap::new();
        let mut items = original.clone();
        items.insert(ROOT.into(), root.clone());
        while let Some(remote_id) = pending.pop_front() {
            ensure!(
                !remote_id.is_empty()
                    && remote_id
                        .chars()
                        .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_'),
                "Invalid identity in change notification"
            );
            if !visited.insert(remote_id.clone()) || remote_id == root.remote_id {
                continue;
            }
            // Events are hints, not authoritative tombstones: delayed events must
            // not undo a newer move or delete an item that has since reappeared.
            let file = match self
                .lookup_remote_file(&remote_id, &root, &mut listings)
                .await
            {
                Ok(file) => {
                    ensure!(
                        file.id == remote_id,
                        "Notification lookup returned a different identity"
                    );
                    if within(&root.uri, &file.path)? {
                        Some(file)
                    } else {
                        None
                    }
                }
                Err(error) if ProviderError::from_error(&error).code == "no_such_item" => None,
                Err(error) => return Err(error),
            };
            if let Some(file) = file {
                if !known.contains_key(&remote_id)
                    && !populated_paths
                        .contains(&canonical(&CrUri::new(&file.path)?.parent()?.to_string())?)
                {
                    continue;
                }
                if file
                    .metadata
                    .as_ref()
                    .is_some_and(|m| m.contains_key(metadata::UPLOAD_SESSION_ID))
                {
                    continue;
                }
                let (item, ancestors) = self.located_item(&file, &root).await?;
                tracing::debug!(
                    remote_id,
                    previous_parent = original.get(&item.id).map(|old| old.parent_id.as_str()),
                    parent = item.parent_id,
                    "Resolved remote file event"
                );
                for ancestor in ancestors {
                    cache_item(&mut items, ancestor)?;
                }
                cache_item(&mut items, item)?;
            } else if let Some(id) = known.get(&remote_id) {
                // A child could have been moved out before its parent's deletion.
                // Confirm each cached descendant rather than deleting it by ancestry.
                for child in descendant_ids(original, id) {
                    if let Some(child) = original.get(&child) {
                        pending.push_back(child.remote_id.clone());
                    }
                }
                items.remove(id);
            }
        }
        validate_parents(&items)?;
        self.state.replace(items);
        Ok(())
    }

    async fn upload(&self, item: &Item, contents: &Path) -> Result<()> {
        ensure!(
            !item.folder && !item.content_version.is_empty(),
            ProviderError::new(
                "unsupported",
                "Cannot upload without an unambiguous base content version"
            )
        );
        self.upload_file(&item.uri, contents, Some(&item.content_version))
            .await
    }

    async fn upload_file(&self, uri: &str, contents: &Path, previous: Option<&str>) -> Result<()> {
        ensure!(!self.control.cancel.is_cancelled(), ProviderError::new("cancelled", "Operation cancelled"));
        let metadata = tokio::fs::symlink_metadata(contents).await?;
        ensure!(
            metadata.is_file(),
            ProviderError::new("unsupported", "Only regular files are supported")
        );
        ensure!(metadata.len() <= i64::MAX as u64, "File is too large");
        let inventory = Arc::new(InventoryDb::with_path(
            self.store.directory.join("uploads.sqlite"),
        )?);
        let abandoned = inventory.get_upload_sessions_by_remote_uri(&self.config.id, uri)?;
        if !abandoned.is_empty() {
            let parent = CrUri::new(uri)?.parent()?.to_string();
            let files = self.list(&parent).await?;
            let target = canonical(uri)?;
            let mut current = None;
            for file in &files {
                if canonical(&file.path)? == target { current = Some(file); break; }
            }
            for session in abandoned {
                ensure!(
                    current.is_none_or(|file| file.metadata.as_ref()
                        .and_then(|values| values.get(metadata::UPLOAD_SESSION_ID))
                        .is_some_and(|id| id == session.session_id())),
                    ProviderError::new("collision", "An earlier upload has an unconfirmed outcome. The existing remote file was not deleted or overwritten.")
                );
                match self.client.delete_upload_session(&DeleteUploadSessionService {
                    id: session.session_id().into(), uri: uri.into(),
                }).await {
                    Ok(()) | Err(ApiError::ApiError { code: 404 | 40016, .. }) => {}
                    Err(error) => return Err(error.into()),
                }
                inventory.delete_upload_session(&session.id)?;
            }
        }
        let result = Uploader::new(self.client.clone(), inventory, UploaderConfig {
            interrupt_active_chunks: true, ..Default::default()
        })
            .with_failed_session_recovery()
            // Chunk workers cancel siblings on failure; that must not cancel the
            // enclosing operation before it reports the error and cleans up.
            .with_cancel_token(self.control.cancel.child_token())
            .upload(
                UploadParams {
                    local_path: contents.into(),
                    remote_uri: uri.into(),
                    file_size: metadata.len(),
                    mime_type: None,
                    last_modified: None,
                    overwrite: previous.is_some(),
                    previous_version: previous.unwrap_or_default().into(),
                    task_id: uuid::Uuid::new_v4().to_string(),
                    drive_id: self.config.id.clone(),
                },
                self.control.clone(),
            )
            .await;
        match result {
            Err(error) if self.control.cancel.is_cancelled() =>
                Err(ProviderError::new("cancelled", format!("Upload cancelled: {error}")).into()),
            result => result,
        }
    }

    async fn create(
        &mut self,
        request_id: &str,
        parent: &str,
        name: &str,
        folder: bool,
        contents: Option<&Path>,
    ) -> Result<Value> {
        validate_name(name)?;
        let parent = self.resolve(parent).await?;
        ensure!(
            parent.folder,
            ProviderError::new("unsupported", "Parent is not a directory")
        );
        ensure!(
            !folder || contents.is_none(),
            ProviderError::new("unsupported", "Directories cannot have file contents")
        );
        ensure!(
            folder || contents.is_some(),
            ProviderError::new(
                "unsupported",
                "Cannot reimport dataless content without a known identity"
            )
        );
        let uri = CrUri::new(&parent.uri)?.join(&[name]).to_string();
        ensure!(!self.is_ignored(&uri, folder, true)?, excluded());
        let digest = if let Some(path) = contents {
            content_digest(path).await?
        } else {
            "folder".into()
        };
        let marker = format!(
            "{:x}",
            Sha256::digest(format!("{}:{request_id}", self.config.id))
        );
        let record = self
            .state
            .creates
            .entry(marker.clone())
            .or_insert_with(|| CreateRecord {
                uri: uri.clone(),
                digest: digest.clone(),
                item: None,
                complete: false,
            })
            .clone();
        ensure!(
            record.uri == uri && record.digest == digest,
            ProviderError::new(
                "conflict",
                "A replayed creation has different contents or location"
            )
        );
        self.store.save_state(&self.state)?;
        if record.complete {
            let previous = record
                .item
                .context("Completed creation is missing its identity")?;
            let current = self.resolve(&previous.id).await?;
            current.check_version(&previous.content_version, &previous.metadata_version)?;
            return Ok(serde_json::to_value(current)?);
        }
        let created: Result<FileResponse> = if folder {
            self.client
                .create_file(&CreateFileService {
                    uri: uri.clone(),
                    file_type: "folder".into(),
                    err_on_conflict: Some(true),
                    metadata: None,
                })
                .await
                .map_err(Into::into)
        } else {
            match self
                .upload_file(&uri, contents.context("Missing file contents")?, None)
                .await
            {
                Ok(()) => self.info(None, Some(&uri)).await,
                Err(error) => Err(error),
            }
        };
        let item = match created {
            Ok(file) => Item::from_remote(&file, parent.id, false)?,
            Err(error)
                if matches!(
                    error.downcast_ref::<ApiError>(),
                    Some(ApiError::ApiError { code: 40004, .. })
                ) =>
            {
                let file = self.info(None, Some(&uri)).await?;
                let item = Item::from_remote(&file, parent.id, false)?;
                // Never adopt an existing file after an ambiguous commit. Let Finder
                // bounce the collision; retaining a duplicate is safer than overwriting.
                self.state.creates.remove(&marker);
                return Err(ProviderError::new(
                    "collision",
                    "An item already exists at this location",
                )
                .with_item(item)
                .into());
            }
            Err(error) if matches!(error.downcast_ref::<ApiError>(), Some(ApiError::ApiError { code: 40049, .. })) => {
                self.state.creates.remove(&marker);
                return Err(error);
            }
            Err(error) => return Err(error),
        };
        self.state.upsert(item.clone());
        if item.folder {
            // macOS created this folder locally, so it is already materialized and
            // may never request a separate enumeration before receiving updates.
            self.state.enumerated_directories.insert(item.id.clone());
        }
        let record = self
            .state
            .creates
            .get_mut(&marker)
            .context("Missing creation intent")?;
        record.item = Some(item.clone());
        record.complete = true;
        Ok(serde_json::to_value(item)?)
    }
}

fn excluded() -> ProviderError {
    ProviderError::new("excluded", "Excluded by an ignore file; kept on this Mac only")
}

fn canonical(uri: &str) -> Result<String> {
    Ok(CrUri::new(uri)?.to_string())
}

fn is_untyped_api_error(error: &anyhow::Error) -> bool {
    matches!(
        error.downcast_ref::<ApiError>(),
        Some(ApiError::ApiError { code: -1, .. })
    )
}

fn relevant_event(
    event: &FileEventData,
    scope: &str,
    populated_paths: &BTreeSet<String>,
) -> Result<bool> {
    if populated_paths.is_empty() {
        return Ok(false);
    }
    let paths: Vec<_> = [&event.from, &event.to]
        .into_iter()
        .filter(|path| !path.is_empty())
        .collect();
    // Older servers can omit path hints. Resolve the item, then check its actual
    // parent before admitting it to the working set.
    if paths.is_empty() {
        return Ok(true);
    }
    for path in paths {
        let uri = if path.starts_with("cloudreve://") {
            CrUri::new(path)?
        } else {
            // Cloudreve emits decoded paths relative to the subscription root.
            // Join components rather than treating '#'/'%' as URI syntax.
            let components: Vec<_> = path
                .trim_start_matches('/')
                .split('/')
                .filter(|part| !part.is_empty())
                .collect();
            for component in &components {
                validate_name(component)?;
            }
            let mut uri = CrUri::new(scope)?;
            uri.join(&components);
            uri
        };
        if populated_paths.contains(&canonical(&uri.parent()?.to_string())?) {
            return Ok(true);
        }
    }
    Ok(false)
}

fn validate_parents(items: &BTreeMap<String, Item>) -> Result<()> {
    for item in items.values().filter(|item| item.id != ROOT) {
        ensure!(
            items
                .get(&item.parent_id)
                .is_some_and(|parent| parent.folder),
            "Cached item has an unresolved parent; reconciliation is required"
        );
    }
    Ok(())
}

fn descendant_ids(items: &BTreeMap<String, Item>, id: &str) -> Vec<String> {
    let mut children: HashMap<&str, Vec<&str>> = HashMap::new();
    for item in items.values().filter(|item| item.id != ROOT) {
        children.entry(&item.parent_id).or_default().push(&item.id);
    }
    let mut pending = vec![id.to_string()];
    let mut visited = BTreeSet::new();
    while let Some(id) = pending.pop() {
        if !visited.insert(id.clone()) {
            continue;
        }
        if let Some(children) = children.get(id.as_str()) {
            pending.extend(children.iter().map(|id| id.to_string()));
        }
    }
    visited.into_iter().collect()
}

fn cache_item(items: &mut BTreeMap<String, Item>, item: Item) -> Result<()> {
    if item.folder
        && let Some(old) = items.get(&item.id)
        && old.uri != item.uri
    {
        let old_uri = old.uri.clone();
        for id in descendant_ids(items, &item.id) {
            if id == item.id {
                continue;
            }
            if let Some(child) = items.get_mut(&id) {
                child.uri = relocated_uri(&old_uri, &item.uri, &child.uri)?;
            }
        }
    }
    items.insert(item.id.clone(), item);
    Ok(())
}

fn relocated_uri(old_parent: &str, new_parent: &str, uri: &str) -> Result<String> {
    ensure!(
        within(old_parent, uri)?,
        "Cached descendant escaped its parent"
    );
    let prefix = CrUri::new(old_parent)?.elements().len();
    let elements = CrUri::new(uri)?.elements();
    Ok(CrUri::new(new_parent)?
        .join(
            &elements[prefix..]
                .iter()
                .map(String::as_str)
                .collect::<Vec<_>>(),
        )
        .to_string())
}

fn within(root: &str, candidate: &str) -> Result<bool> {
    let root = CrUri::new(root)?;
    let candidate = CrUri::new(candidate)?;
    Ok(!root.is_search()
        && !candidate.is_search()
        && root.base(true) == candidate.base(true)
        && candidate.elements().starts_with(&root.elements()))
}

async fn content_digest(path: &Path) -> Result<String> {
    ensure!(
        tokio::fs::symlink_metadata(path).await?.is_file(),
        ProviderError::new(
            "unsupported",
            "Symlinks and special files cannot be synchronized"
        )
    );
    let mut file = tokio::fs::File::open(path).await?;
    let mut hash = Sha256::new();
    let mut buffer = vec![0; 128 * 1024];
    loop {
        let size = file.read(&mut buffer).await?;
        if size == 0 {
            break;
        }
        hash.update(&buffer[..size]);
    }
    Ok(format!("{:x}", hash.finalize()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn domain_boundaries_are_component_based_and_names_are_escaped() {
        assert!(within("cloudreve://my/work", "cloudreve://my/work/a").unwrap());
        assert!(!within("cloudreve://my/work", "cloudreve://my/work-other/a").unwrap());
        assert!(!within("cloudreve://my/work", "cloudreve://share/work/a").unwrap());
        for name in ["..", ".", "a/b", "a\0b", ""] {
            assert!(validate_name(name).is_err());
        }
        let uri = CrUri::new("cloudreve://my/work")
            .unwrap()
            .join(&["a#b?c%20.txt"])
            .to_string();
        assert_eq!(
            CrUri::new(&uri).unwrap().elements().last().unwrap(),
            "a#b?c%20.txt"
        );
    }

    #[test]
    fn content_and_metadata_conflicts_never_succeed() {
        let item = Item::from_remote(
            &FileResponse {
                id: "a".into(),
                name: "test".into(),
                primary_entity: Some("new".into()),
                ..Default::default()
            },
            ROOT.into(),
            false,
        )
        .unwrap();
        assert_eq!(
            ProviderError::from_error(
                &item
                    .check_version("old", &item.metadata_version)
                    .unwrap_err()
            )
            .code,
            "conflict"
        );
        assert!(item.check_version("new", "old").is_err());
        assert!(item.check_version("new", &item.metadata_version).is_ok());
    }
}
