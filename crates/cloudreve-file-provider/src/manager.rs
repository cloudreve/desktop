use crate::{
    native,
    store::{DomainStore, private_dir, read_json},
    watcher::{Role, Watcher},
};
use anyhow::{Context, Result, ensure};
use cloudreve_sync::{
    Credentials, DriveConfig, DriveInfo, DriveInfoStatus, EventBroadcaster, StatusSummary,
    drive::{ignore::IgnoreMatcher, types::CapacitySummary},
};
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::{
    collections::{HashMap, HashSet},
    path::PathBuf,
    sync::Arc,
    time::Duration,
};
use tokio::sync::Mutex;
use tokio_util::sync::CancellationToken;

#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum DomainStatus {
    Ready,
    NeedsEnablement,
    Disconnected,
}

pub struct DriveManager {
    directory: PathBuf,
    events: Arc<EventBroadcaster>,
    unavailable: Mutex<HashSet<String>>,
    watchers: Mutex<HashMap<String, Watcher>>,
    notification_stop: CancellationToken,
    storage: Arc<Mutex<HashMap<String, CapacitySummary>>>,
}

impl DriveManager {
    pub fn new(events: Arc<EventBroadcaster>) -> Result<Self> {
        let directory: String = native::call(json!({ "kind": "storage" }))?;
        let directory = PathBuf::from(directory);
        private_dir(&directory)?;
        Ok(Self {
            directory,
            events,
            unavailable: Mutex::default(),
            watchers: Mutex::default(),
            notification_stop: CancellationToken::new(),
            storage: Arc::default(),
        })
    }

    pub async fn load(&self) -> Result<()> {
        let drives = self.configurations()?;
        if drives.is_empty() {
            self.events.no_drive();
        }
        for config in drives {
            let result = async {
                let status = self.register(&config).await?;
                self.apply_domain_status(&config.id, status).await
            }
            .await;
            if let Err(error) = result {
                tracing::error!(drive = %config.id, %error, "Cannot register File Provider domain");
                self.unavailable.lock().await.insert(config.id);
            }
        }
        Ok(())
    }

    async fn start_watcher(&self, id: &str) -> Result<()> {
        let mut watchers = self.watchers.lock().await;
        if !watchers.contains_key(id) {
            // Credentials may have been renewed while the extension was disabled.
            native::call_async::<bool>(json!({ "kind": "reauthorized", "id": id })).await?;
            watchers.insert(
                id.into(),
                Watcher::start(self.directory.clone(), id.into(), Role::Host)?,
            );
        }
        Ok(())
    }

    async fn apply_domain_status(&self, id: &str, status: DomainStatus) -> Result<()> {
        if status == DomainStatus::Ready {
            self.start_watcher(id).await?;
            self.unavailable.lock().await.remove(id);
        } else {
            self.watchers.lock().await.remove(id);
            self.unavailable.lock().await.insert(id.into());
        }
        Ok(())
    }

    fn configurations(&self) -> Result<Vec<DriveConfig>> {
        read_configurations(&self.directory)
    }

    async fn register(&self, config: &DriveConfig) -> Result<DomainStatus> {
        native::call_async(json!({ "kind": "add", "id": config.id, "name": config.name })).await
    }

    pub async fn check_provider_setup(&self, id: &str) -> Result<DomainStatus> {
        ensure!(
            self.configurations()?.iter().any(|config| config.id == id),
            "Unknown drive"
        );
        let statuses: HashMap<String, DomainStatus> =
            native::call_async(json!({ "kind": "domain_status" })).await?;
        let status = *statuses
            .get(id)
            .context("File Provider domain is not registered")?;
        self.apply_domain_status(id, status).await?;
        Ok(status)
    }

    pub async fn add_drive(&self, mut config: DriveConfig) -> Result<String> {
        let uri = cloudreve_api::models::uri::CrUri::new(&config.remote_path)?;
        ensure!(
            !uri.is_search() && uri.fs() == "my",
            "File Provider currently supports personal-drive directories only"
        );
        config.sync_path = PathBuf::new();
        let directory = self.directory.clone();
        let saved = config.clone();
        tokio::task::spawn_blocking(move || -> Result<()> {
            let store = DomainStore::open(&directory, &saved.id, &CancellationToken::new())?;
            ensure!(
                !store.directory.join("config.json").try_exists()?,
                "Drive is already configured"
            );
            store.save_config(&saved)
        })
        .await??;
        let status = self.register(&config).await.map_err(|error| {
            tracing::error!(drive = %config.id, error = %format!("{error:#}"), "File Provider registration failed");
            error.context("Drive credentials were saved, but File Provider registration failed; restart the signed app to retry")
        })?;
        self.apply_domain_status(&config.id, status).await?;
        Ok(config.id)
    }

    pub async fn remove_drive(&self, id: &str) -> Result<Option<DriveConfig>> {
        let Some(mut config) = self.configurations()?.into_iter().find(|c| c.id == id) else {
            return Ok(None);
        };
        let preserved: String = native::call_async(json!({ "kind": "remove", "id": id })).await?;
        self.watchers.lock().await.remove(id);
        tracing::info!(drive = id, preserved = %preserved, "Removed File Provider domain; downloaded data preserved by macOS");
        let directory = self.directory.clone();
        let id = id.to_owned();
        tokio::task::spawn_blocking(move || -> Result<()> {
            let store = DomainStore::open(&directory, &id, &CancellationToken::new())?;
            std::fs::remove_file(store.directory.join("config.json"))?;
            Ok(())
        })
        .await??;
        if self.configurations()?.is_empty() {
            self.events.no_drive();
        }
        config.credentials = Credentials::default();
        Ok(Some(config))
    }

    pub async fn update_drive_credentials(
        &self,
        id: &str,
        name: String,
        site: String,
        credentials: Credentials,
        user: &str,
    ) -> Result<()> {
        let directory = self.directory.clone();
        let id = id.to_owned();
        let user = user.to_owned();
        let updated = tokio::task::spawn_blocking(move || -> Result<DriveConfig> {
            let store = DomainStore::open(&directory, &id, &CancellationToken::new())?;
            let mut config = store.config()?;
            ensure!(
                config.instance_url == site && config.user_id == user,
                "Reauthorization must use the same site and account"
            );
            config.name = name;
            config.credentials = credentials;
            store.save_config(&config)?;
            Ok(config)
        })
        .await??;
        let status = self.register(&updated).await?;
        self.apply_domain_status(&updated.id, status).await?;
        if status == DomainStatus::Ready {
            native::call_async::<bool>(json!({ "kind": "reauthorized", "id": updated.id })).await?;
            if let Some(watcher) = self.watchers.lock().await.get(&updated.id) {
                watcher.wake();
            }
        }
        Ok(())
    }

    pub async fn list_drives(&self) -> Result<Vec<DriveConfig>> {
        let mut drives = self.configurations()?;
        // The UI needs display information, never the extension's refresh tokens.
        for drive in &mut drives {
            drive.credentials = Credentials::default();
        }
        Ok(drives)
    }

    pub async fn get_status_summary(&self, drive_id: Option<&str>) -> Result<StatusSummary> {
        let drives = self.list_drives().await?;
        let mut active_tasks = Vec::new();
        let mut finished_tasks = Vec::new();
        for drive in drives
            .iter()
            .filter(|drive| drive_id.is_none_or(|id| id == drive.id))
        {
            let (active, finished) = crate::activity::recent(&self.directory.join(&drive.id))?;
            active_tasks.extend(active.into_iter().filter(|task|
                matches!(task.task.task_type.as_str(), "upload" | "download")));
            finished_tasks.extend(finished.into_iter().filter(|task|
                matches!(task.task_type.as_str(), "upload" | "download" | "delete" | "remove_from_cloud")));
        }
        active_tasks.sort_by_key(|task| std::cmp::Reverse(task.task.updated_at));
        finished_tasks.sort_by_key(|task| std::cmp::Reverse(task.updated_at));
        finished_tasks.truncate(100);
        Ok(StatusSummary {
            drives,
            active_count: active_tasks.len() as i64,
            active_tasks,
            finished_tasks,
        })
    }

    pub async fn get_drives_info(&self) -> Result<Vec<DriveInfo>> {
        let configs = self.configurations()?;
        let statuses: HashMap<String, DomainStatus> =
            native::call_async(json!({ "kind": "domain_status" })).await?;
        for config in &configs {
            if let Some(status) = statuses.get(&config.id) {
                self.apply_domain_status(&config.id, *status).await?;
            } else {
                self.watchers.lock().await.remove(&config.id);
            }
        }
        let ready = configs.iter().map(|config| &config.id)
            .filter(|id| statuses.get(*id) == Some(&DomainStatus::Ready));
        self.refresh_storage(ready).await;
        let storage = self.storage.lock().await;
        let unavailable = self.unavailable.lock().await;
        Ok(configs
            .into_iter()
            .map(|config| {
                let max_downloads = config.max_downloads();
                DriveInfo {
                status: if statuses.get(&config.id) == Some(&DomainStatus::NeedsEnablement) {
                    DriveInfoStatus::NeedsEnablement
                } else if unavailable.contains(&config.id)
                    || statuses.get(&config.id) != Some(&DomainStatus::Ready)
                {
                    DriveInfoStatus::Unavailable
                } else if chrono::DateTime::parse_from_rfc3339(&config.credentials.refresh_expires)
                    .is_ok_and(|expires| expires <= chrono::Utc::now())
                {
                    DriveInfoStatus::CredentialExpired
                } else {
                    DriveInfoStatus::SystemManaged
                },
                capacity: storage.get(&config.id).cloned(),
                id: config.id,
                name: config.name,
                instance_url: config.instance_url,
                remote_path: config.remote_path,
                sync_path: String::new(),
                icon_path: config.icon_path,
                raw_icon_path: config.raw_icon_path,
                enabled: config.enabled,
                user_id: config.user_id,
                virtual_files: !config.disable_virtual_files,
                max_downloads,
            }})
            .collect())
    }

    /// Waits at most two seconds, so that a slow server or a busy drive does not hold up Settings.
    async fn refresh_storage(&self, ids: impl Iterator<Item = &String>) {
        let cancel = CancellationToken::new();
        let tasks: Vec<_> = ids.cloned().map(|id| {
            let (root, storage, cancel) = (self.directory.clone(), self.storage.clone(), cancel.clone());
            // Never aborted: it may be renewing the login
            tokio::spawn(async move {
                match crate::backend::capacity(root, id.clone(), cancel).await {
                    Ok(capacity) => { storage.lock().await.insert(id, capacity); }
                    Err(error) => tracing::debug!(drive = %id, %error, "Cannot read the used storage"),
                }
            })
        }).collect();
        let _ = tokio::time::timeout(Duration::from_secs(2), futures::future::join_all(tasks)).await;
        cancel.cancel();
    }

    pub async fn get_sync_status(&self, id: &str) -> Result<serde_json::Value> {
        ensure!(
            self.configurations()?.iter().any(|c| c.id == id),
            "Unknown drive"
        );
        Ok(json!({ "managed_by": "file_provider", "status": "unknown" }))
    }

    pub fn conflicts(&self) -> Result<Vec<crate::model::ConflictInfo>> {
        let mut result = Vec::new();
        for config in self.configurations()? {
            let path = self.directory.join(&config.id).join("state.json");
            if !path.try_exists()? {
                continue;
            }
            let state: crate::store::Snapshot = read_json(&path)?;
            for (id, record) in state
                .conflicts
                .into_iter()
                .filter(|(_, record)| record.resolved.is_none() && !record.remote.folder)
            {
                result.push(crate::model::ConflictInfo {
                    drive_id: config.id.clone(),
                    item_id: id,
                    conflict_id: record.id,
                    path: cloudreve_api::models::uri::CrUri::new(&record.remote.uri)?
                        .path()
                        .clone(),
                    local_size: record.local_size,
                    remote_size: record.remote.size,
                    remote_modified: record.remote.modified,
                    waiting_for_system: record.choice.is_some(),
                    error: record.error,
                });
            }
        }
        Ok(result)
    }

    pub async fn resolve_conflict(
        &self,
        drive_id: &str,
        item_id: String,
        conflict_id: String,
        choice: crate::ConflictChoice,
    ) -> Result<()> {
        ensure!(
            self.configurations()?
                .iter()
                .any(|config| config.id == drive_id),
            "Unknown drive"
        );
        let directory = self.directory.clone();
        let domain = drive_id.to_string();
        let store = tokio::task::spawn_blocking(move || {
            DomainStore::open(&directory, &domain, &CancellationToken::new())
        })
        .await??;
        crate::backend::execute(
            store,
            crate::Operation::ChooseConflict {
                id: item_id.clone(),
                conflict_id,
                choice,
            },
            Arc::default(),
        )
        .await?;
        native::call_async::<bool>(
            json!({ "kind": "retry_conflict", "id": drive_id, "item": item_id }),
        )
        .await?;
        Ok(())
    }

    pub async fn sync_drive(&self, drive_id: &str) -> Result<()> {
        ensure!(self.check_provider_setup(drive_id).await? == DomainStatus::Ready,
            "Enable this drive's File Provider before synchronizing");
        let directory = self.directory.clone();
        let domain = drive_id.to_owned();
        let store = tokio::task::spawn_blocking(move ||
            DomainStore::open(&directory, &domain, &CancellationToken::new())).await??;
        crate::backend::execute(store, crate::Operation::Reconcile, Arc::default()).await?;
        native::call_async::<bool>(json!({ "kind": "signal", "id": drive_id })).await?;
        native::call_async::<bool>(json!({ "kind": "retry_network", "id": drive_id })).await?;
        native::call_async::<bool>(json!({ "kind": "retry_excluded", "id": drive_id })).await?;
        Ok(())
    }

    pub fn conflict_backup(
        &self,
        drive_id: &str,
        item_id: &str,
        conflict_id: &str,
    ) -> Result<PathBuf> {
        ensure!(
            self.configurations()?
                .iter()
                .any(|config| config.id == drive_id),
            "Unknown drive"
        );
        let state: crate::store::Snapshot =
            read_json(&self.directory.join(drive_id).join("state.json"))?;
        let record = state
            .conflicts
            .get(item_id)
            .context("Conflict no longer exists")?;
        ensure!(
            record.id == conflict_id,
            "Conflict changed; refresh before opening the backup"
        );
        let id = uuid::Uuid::parse_str(conflict_id)?;
        Ok(self
            .directory
            .join(drive_id)
            .join("conflicts")
            .join(format!("{id}.data")))
    }

    pub fn start_notifications(self: &Arc<Self>) {
        let manager = self.clone();
        tokio::spawn(async move {
            let mut tick = tokio::time::interval(std::time::Duration::from_secs(3));
            loop {
                tokio::select! {
                    _ = manager.notification_stop.cancelled() => return,
                    _ = tick.tick() => {}
                }
                if !cloudreve_sync::ConfigManager::get()
                    .get_config()
                    .notify_file_conflict
                {
                    continue;
                }
                if let Err(error) = manager.notify_conflicts().await {
                    tracing::warn!(%error, "Cannot deliver conflict notifications");
                }
            }
        });
    }

    async fn notify_conflicts(&self) -> Result<()> {
        let marker = self.directory.join("notified-conflicts.json");
        let mut notified: HashSet<String> = if marker.try_exists()? {
            read_json(&marker)?
        } else {
            HashSet::new()
        };
        let previous = notified.clone();
        let conflicts = self.conflicts()?;
        for conflict in &conflicts {
            if notified.contains(&conflict.conflict_id) {
                continue;
            }
            let delivered: bool = native::call_async(json!({
                "kind": "notify_conflict", "key": conflict.conflict_id,
                "name": std::path::Path::new(&conflict.path).file_name().and_then(|name| name.to_str()).unwrap_or("Cloudreve"),
                "language": cloudreve_sync::ConfigManager::get().language(),
            })).await?;
            if delivered {
                notified.insert(conflict.conflict_id.clone());
            }
        }
        notified.retain(|id| conflicts.iter().any(|conflict| &conflict.conflict_id == id));
        if notified != previous {
            crate::store::atomic_write(&marker, &notified)?;
        }
        Ok(())
    }

    pub async fn get_ignore_patterns(&self, id: &str) -> Result<Vec<String>> {
        let config = self.configurations()?.into_iter().find(|config| config.id == id);
        Ok(config.context("Unknown drive")?.ignore_patterns)
    }

    pub async fn update_ignore_patterns(&self, id: &str, patterns: Vec<String>) -> Result<()> {
        IgnoreMatcher::new(&patterns, PathBuf::new())?;
        drop(self.edit_config(id, |config| config.ignore_patterns = patterns).await?);
        // Offers us again what the old patterns kept out of the cloud
        native::call_async::<bool>(json!({ "kind": "retry_excluded", "id": id })).await?;
        Ok(())
    }

    async fn edit_config(
        &self,
        id: &str,
        edit: impl FnOnce(&mut DriveConfig) + Send + 'static,
    ) -> Result<DomainStore> {
        ensure!(
            self.configurations()?.iter().any(|config| config.id == id),
            "Unknown drive"
        );
        let directory = self.directory.clone();
        let domain = id.to_owned();
        tokio::task::spawn_blocking(move || {
            let store = DomainStore::open(&directory, &domain, &CancellationToken::new())?;
            let mut config = store.config()?;
            edit(&mut config);
            store.save_config(&config)?;
            Ok(store)
        })
        .await?
    }

    pub async fn set_virtual_files(&self, id: &str, enabled: bool) -> Result<()> {
        let store = self
            .edit_config(id, move |config| config.disable_virtual_files = !enabled)
            .await?;
        // Opening a session applies the new setting to the items that macOS knows about
        crate::backend::execute(store, crate::Operation::Anchor, Arc::default()).await?;
        native::call_async::<bool>(json!({ "kind": "signal", "id": id })).await?;
        Ok(())
    }

    /// The extension reads it before every download.
    pub async fn set_max_downloads(&self, id: &str, count: usize) -> Result<()> {
        drop(self.edit_config(id, move |config| config.max_downloads = Some(count)).await?);
        Ok(())
    }

    pub async fn shutdown(&self) {
        self.notification_stop.cancel();
        self.watchers.lock().await.clear();
    }
}

fn read_configurations(directory: &std::path::Path) -> Result<Vec<DriveConfig>> {
    let mut drives = Vec::new();
    for entry in std::fs::read_dir(directory)? {
        let entry = entry?;
        if !entry.file_type()?.is_dir() {
            continue;
        }
        let id = entry.file_name().to_string_lossy().to_string();
        if uuid::Uuid::parse_str(&id).is_err() {
            continue;
        }
        let path = entry.path().join("config.json");
        if path.try_exists()? {
            let config: DriveConfig =
                read_json(&path).context("Cannot load File Provider drive")?;
            ensure!(config.id == id, "Domain configuration identity mismatch");
            if config.enabled {
                drives.push(config);
            }
        }
    }
    drives.sort_by(|a, b| a.id.cmp(&b.id));
    Ok(drives)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn popup_history_only_includes_file_transfers() {
        let directory = tempfile::tempdir().unwrap();
        let domain = uuid::Uuid::new_v4().to_string();
        let store = DomainStore::open(directory.path(), &domain, &CancellationToken::new()).unwrap();
        store.save_config(&DriveConfig { id: domain.clone(), enabled: true, ..Default::default() }).unwrap();
        let source = directory.path().join("local");
        std::fs::write(&source, b"data").unwrap();
        let mut upload = crate::activity::Activity::start(directory.path(), &domain, &uuid::Uuid::new_v4().to_string(),
            &crate::Operation::Create { request_id:"local".into(), parent:"root".into(), name:"upload.txt".into(), folder:false, contents:Some(source) }).unwrap().unwrap();
        upload.finish(&Ok(json!({"id":"0:file"}))).unwrap();
        drop(upload);
        let mut download = crate::activity::Activity::start(directory.path(), &domain, &uuid::Uuid::new_v4().to_string(),
            &crate::Operation::Fetch { id: "0:file".into(), version: None, destination: directory.path().join("download") }).unwrap().unwrap();
        download.finish(&Ok(json!({"id":"0:file"}))).unwrap();
        drop(download);
        let mut refresh = crate::activity::Activity::start(directory.path(), &domain, &uuid::Uuid::new_v4().to_string(),
            &crate::Operation::Reconcile).unwrap().unwrap();
        refresh.finish(&Ok(json!({}))).unwrap();
        drop(refresh);
        let manager = DriveManager {
            directory: directory.path().into(), events: Arc::new(EventBroadcaster::new(8)),
            unavailable: Mutex::default(), watchers: Mutex::default(), notification_stop: CancellationToken::new(),
            storage: Arc::default(),
        };
        let summary = manager.get_status_summary(None).await.unwrap();
        let mut kinds: Vec<_> = summary.finished_tasks.iter().map(|task| task.task_type.as_str()).collect();
        kinds.sort();
        assert_eq!(kinds, ["download", "upload"]);
    }

    #[tokio::test]
    async fn waiting_for_enablement_preserves_authorization_and_journal_without_starting_events() {
        let directory = tempfile::tempdir().unwrap();
        let config = DriveConfig {
            id: uuid::Uuid::new_v4().to_string(),
            enabled: true,
            credentials: Credentials {
                refresh_token: "test-refresh-token".into(),
                ..Default::default()
            },
            ..Default::default()
        };
        let store =
            DomainStore::open(directory.path(), &config.id, &CancellationToken::new()).unwrap();
        store.save_config(&config).unwrap();
        let snapshot = store.state().unwrap();
        store.save_state(&snapshot).unwrap();
        drop(store);
        let manager = DriveManager {
            directory: directory.path().into(),
            events: Arc::new(EventBroadcaster::new(8)),
            unavailable: Mutex::default(),
            watchers: Mutex::default(),
            notification_stop: CancellationToken::new(),
            storage: Arc::default(),
        };
        for _ in 0..2 {
            manager
                .apply_domain_status(&config.id, DomainStatus::NeedsEnablement)
                .await
                .unwrap();
        }
        assert!(manager.watchers.lock().await.is_empty());
        let drives = manager.list_drives().await.unwrap();
        assert_eq!(drives.len(), 1);
        assert_eq!(drives[0].id, config.id);
        assert!(drives[0].credentials.refresh_token.is_empty());
        let store =
            DomainStore::open(directory.path(), &config.id, &CancellationToken::new()).unwrap();
        assert_eq!(
            store.config().unwrap().credentials.refresh_token,
            config.credentials.refresh_token
        );
        assert_eq!(store.state().unwrap(), snapshot);
    }
}
