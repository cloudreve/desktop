use crate::{
    cfapi::{
        metadata::Metadata,
        placeholder::{LocalFileInfo, OpenOptions, PinState, UpdateOptions},
        placeholder_file::PlaceholderFile,
    },
    drive::{
        commands::MountCommand,
        ignore::{is_ignore_file, unsynced_ignore_file},
        mounts::Mount,
        placeholder::{CrPlaceholder, clear_excluded, hydrate_file, mark_excluded},
        utils::{local_path_to_cr_uri, remote_path_to_local_relative_path},
    },
    inventory::{ConflictState, FileMetadata, MetadataEntry, NewTaskRecord, TaskStatus},
    tasks::TaskPayload,
};
use anyhow::{Context, Result};
use chrono::{DateTime, Utc};
use cloudreve_api::{
    ApiError,
    api::{ExplorerApi, explorer::ExplorerApiExt},
    error::ErrorCode,
    models::{
        explorer::{DeleteFileService, FileResponse, file_type, metadata},
        uri::CrUri,
    },
};
use notify_debouncer_full::notify::event::{
    AccessKind, CreateKind, EventKind, ModifyKind, RemoveKind, RenameMode,
};
use notify_debouncer_full::{DebouncedEvent, notify::Event};
use nt_time::FileTime;
use std::{
    collections::{HashMap, HashSet},
    ffi::OsString,
    fmt, fs, io,
    path::{Path, PathBuf},
    time::SystemTime,
};
use tokio::task;
use uuid::Uuid;

pub fn cloud_file_to_placeholder(
    file: &FileResponse,
    _local_path: &PathBuf,
    remote_path: &CrUri,
) -> Result<PlaceholderFile> {
    let file_uri = CrUri::new(&file.path)?;
    let relative_path = remote_path_to_local_relative_path(&file_uri, &remote_path)?;
    tracing::trace!(target: "drive::sync", file_uri = %file_uri.to_string(), remote_path = %remote_path.to_string(), relative_path = %relative_path.to_string_lossy(), "Relative path");
    let primary_entity = OsString::from(file.primary_entity.as_ref().unwrap_or(&String::new()));
    // Remove leading slash if presented

    // Parse RFC time string to unix timestamp
    let created_at =
        FileTime::from_unix_time(file.created_at.parse::<DateTime<Utc>>()?.timestamp())?;
    let last_modified =
        FileTime::from_unix_time(file.updated_at.parse::<DateTime<Utc>>()?.timestamp())?;

    tracing::trace!(target: "drive::sync::cloud_file_to_placeholder", relative_path = %relative_path.to_string_lossy(), "Relative path");

    Ok(PlaceholderFile::new(relative_path)
        .metadata(
            match file.file_type == file_type::FOLDER {
                true => Metadata::directory(),
                false => Metadata::file(),
            }
            .size(file.size as u64)
            .changed(last_modified)
            .written(last_modified)
            .created(created_at),
        )
        .mark_in_sync()
        .overwrite()
        .blob(primary_entity.into_encoded_bytes()))
}

pub fn cloud_file_to_metadata_entry(
    file: &FileResponse,
    drive_id: &Uuid,
    local_path: &PathBuf,
) -> Result<MetadataEntry> {
    let mut local_path = local_path.clone();
    local_path.push(file.name.clone());
    let local_path_str = local_path.to_str();
    if local_path_str.is_none() {
        tracing::error!(
            target: "drive::mounts",
            local_path = %local_path.display(),
            error = "Failed to convert local path to string"
        );
        return Err(anyhow::anyhow!("Failed to convert local path to string"));
    }

    // Parse RFC time string to unix timestamp
    let created_at = file.created_at.parse::<DateTime<Utc>>()?.timestamp();
    let last_modified = file.updated_at.parse::<DateTime<Utc>>()?.timestamp();

    Ok(MetadataEntry::new(
        drive_id.clone(),
        local_path_str.unwrap(),
        file.file_type == file_type::FOLDER,
    )
    .with_created_at(created_at)
    .with_updated_at(last_modified)
    .with_permissions(file.permission.as_ref().unwrap_or(&String::new()).clone())
    .with_shared(file.shared.unwrap_or(false))
    .with_size(file.size)
    .with_etag(
        file.primary_entity
            .as_ref()
            .unwrap_or(&String::new())
            .clone(),
    )
    .with_metadata(file.metadata.as_ref().unwrap_or(&HashMap::new()).clone()))
}

pub fn is_symbolic_link(file: &FileResponse) -> bool {
    return file.metadata.is_some()
        && file
            .metadata
            .as_ref()
            .unwrap()
            .get(metadata::SHARE_REDIRECT)
            .is_some();
}

pub type GroupedFsEvents = HashMap<EventKind, Vec<Event>>;

const REMOTE_PAGE_SIZE: i32 = 1000;

/// Activity types shown in the tray popup. These records are never queued as tasks.
pub(crate) const DELETED: &str = "delete";
const REMOVED_FROM_CLOUD: &str = "remove_from_cloud";

/// Groups filesystem events by their first-level EventKind.
///
/// This function groups events into a HashMap where the key is the first-level EventKind
/// (normalized to use ::Any for nested variants) and the value is a vector of events.
///
/// # Arguments
/// * `events` - A vector of DebouncedEvent to be grouped
///
/// # Returns
/// A HashMap mapping EventKind to Vec<DebouncedEvent>
pub fn group_fs_events(events: Vec<DebouncedEvent>) -> GroupedFsEvents {
    let mut grouped: GroupedFsEvents = HashMap::new();

    for event in events {
        let normalized_kind = normalize_event_kind(&event.kind);
        grouped
            .entry(normalized_kind)
            .or_insert_with(Vec::new)
            .push(event.event);
    }

    grouped
}

/// Normalizes an EventKind to its first-level representation.
///
/// This helper function converts all nested EventKind variants to use their ::Any variant,
/// effectively grouping by the first level only. This can be extended to support deeper
/// level matching by adding parameters for match depth or specific variant matching.
///
/// # Arguments
/// * `kind` - The EventKind to normalize
///
/// # Returns
/// A normalized EventKind representing the first level only
fn normalize_event_kind(kind: &EventKind) -> EventKind {
    match kind {
        EventKind::Any => EventKind::Any,
        EventKind::Access(_) => EventKind::Access(AccessKind::Any),
        EventKind::Create(_) => EventKind::Create(CreateKind::Any),
        EventKind::Modify(modify_kind) => match modify_kind {
            ModifyKind::Name(rename_mode) => match rename_mode {
                RenameMode::Both => EventKind::Modify(ModifyKind::Name(RenameMode::Both)),
                _ => EventKind::Modify(ModifyKind::Any),
            },
            _ => EventKind::Modify(ModifyKind::Any),
        },
        EventKind::Remove(_) => EventKind::Remove(RemoveKind::Any),
        EventKind::Other => EventKind::Other,
    }
}

pub use crate::drive::types::SyncMode;

const CONFLICT_PREFIX: &str = "__conflict__";

#[allow(dead_code)]
#[derive(Debug, Clone)]
enum SyncAction {
    CreatePlaceholderAndInventory {
        path: PathBuf,
        remote: FileResponse,
    },
    // Update inventory and placehodler metadata, conver to placehodler if it's not one
    UpdateInventoryFromRemote {
        path: PathBuf,
        remote: FileResponse,
        invalidate_all: bool,
    },
    QueueUpload {
        path: PathBuf,
        reason: UploadReason,
    },
    QueueDownload {
        path: PathBuf,
        remote: FileResponse,
    },
    // Download the content of an up-to-date placeholder
    Hydrate {
        path: PathBuf,
    },
    DeleteLocalAndInventory {
        path: PathBuf,
        skip_if_not_empty: bool,
    },
    CreateRemoteFolderIfExist {
        path: PathBuf,
    },
    RenameLocalWithConflict {
        original: PathBuf,
        renamed: PathBuf,
    },
}

#[derive(Debug, Clone, Copy)]
enum UploadReason {
    RemoteMismatch,
    RemoteMissing,
}

#[derive(Debug, Clone, Copy)]
enum WalkReason {
    ModePropagation,
    DiffTriggered,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum WalkTiming {
    Immediate,
    Deferred,
}

#[derive(Debug, Clone)]
struct WalkRequest {
    path: PathBuf,
    mode: SyncMode,
    reason: WalkReason,
    timing: WalkTiming,
}

#[derive(Default)]
struct SyncPlan {
    actions: Vec<SyncAction>,
    walk_requests: Vec<WalkRequest>,
    ignored: Vec<(PathBuf, FileResponse)>,
    download_all: bool,
}

impl SyncPlan {
    /// Ignore files always stay on disk: their rules apply before anyone opens them.
    fn keeps_local(&self, path: &Path) -> bool {
        self.download_all || is_ignore_file(path)
    }
}

// Debug print for SyncPlan
impl fmt::Debug for SyncPlan {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        writeln!(
            f,
            "SyncPlan ({} actions, {} walks):",
            self.actions.len(),
            self.walk_requests.len()
        )?;

        for (i, action) in self.actions.iter().enumerate() {
            writeln!(f, "  [{}] {:?}", i, action)?;
        }

        for (i, walk) in self.walk_requests.iter().enumerate() {
            writeln!(f, "  [W{}] {:?}", i, walk)?;
        }

        Ok(())
    }
}

#[derive(Debug)]
struct SyncErrorEntry {
    path: PathBuf,
    error: anyhow::Error,
}

#[derive(Debug)]
struct SyncAggregateError {
    context: String,
    entries: Vec<SyncErrorEntry>,
}

impl SyncAggregateError {
    fn new(context: impl Into<String>) -> Self {
        Self {
            context: context.into(),
            entries: Vec::new(),
        }
    }

    fn push<E>(&mut self, path: PathBuf, error: E)
    where
        E: Into<anyhow::Error>,
    {
        self.entries.push(SyncErrorEntry {
            path,
            error: error.into(),
        });
    }

    fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    fn into_result(self) -> Result<()> {
        if self.is_empty() {
            Ok(())
        } else {
            Err(self.into())
        }
    }
}

impl fmt::Display for SyncAggregateError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        writeln!(
            f,
            "{} encountered {} error(s):",
            self.context,
            self.entries.len()
        )?;
        for entry in &self.entries {
            writeln!(f, "- {}: {}", entry.path.display(), entry.error)?;
        }
        Ok(())
    }
}

impl std::error::Error for SyncAggregateError {}

// fn local_has_pending_changes(local: &LocalFileInfo, _inventory: Option<&FileMetadata>) -> bool {
//     !local.is_placeholder() || !local.in_sync() ||

//     // if let (Some(last_modified), Some(entry)) = (local.last_modified, inventory) {
//     //     if let Some(last_modified_secs) = system_time_to_unix_secs(last_modified) {
//     //         return last_modified_secs > entry.updated_at;
//     //     }
//     // }
// }

#[allow(dead_code)]
fn system_time_to_unix_secs(time: SystemTime) -> Option<i64> {
    match time.duration_since(SystemTime::UNIX_EPOCH) {
        Ok(duration) => Some(duration.as_secs() as i64),
        Err(err) => {
            let duration = err.duration();
            Some(-(duration.as_secs() as i64))
        }
    }
}

fn generate_conflict_path(path: &Path) -> PathBuf {
    let timestamp = Utc::now().format("%Y%m%d%H%M%S");
    let stem = path
        .file_stem()
        .and_then(|value| value.to_str())
        .unwrap_or("item");
    let ext = path.extension().and_then(|value| value.to_str());
    let mut new_name = format!("{}{}_{}", CONFLICT_PREFIX, timestamp, stem);
    if let Some(ext) = ext {
        new_name.push('.');
        new_name.push_str(ext);
    }
    let mut conflict_path = path.to_path_buf();
    conflict_path.set_file_name(new_name);
    conflict_path
}

/// Marks an online folder as fully listed, so Windows does not request its children on first access.
fn mark_folder_populated(directory: &Path) -> windows::core::Result<()> {
    OpenOptions::new()
        .write_access()
        .open(directory)?
        .update(
            UpdateOptions::default().mark_in_sync().has_no_children(),
            None,
        )
        .map(|_| ())
}

fn next_child_mode(mode: SyncMode) -> SyncMode {
    match mode {
        SyncMode::ApplyIgnoreFiles => SyncMode::ApplyIgnoreFiles,
        SyncMode::FullHierarchy => SyncMode::FullHierarchy,
        SyncMode::PathAndFirstLayer => SyncMode::PathOnly,
        SyncMode::PathOnly => SyncMode::PathOnly,
    }
}

/// Result of collecting child targets, including pre-fetched remote file info.
struct CollectChildResult {
    /// All child paths (union of local and remote).
    paths: Vec<PathBuf>,
    /// Pre-fetched remote file info keyed by local path.
    remote_files: HashMap<PathBuf, FileResponse>,
}

impl Mount {
    /// Syncs a list of local paths by grouping them under their parent directories.
    pub async fn sync_paths(&self, local_paths: Vec<PathBuf>, mode: SyncMode) -> Result<()> {
        let _sync_guard = self.sync_lock.lock().await;

        if local_paths.is_empty() {
            tracing::debug!(target: "drive::sync", id = %self.id, "No paths provided for sync");
            return Ok(());
        }

        let mut grouped: HashMap<PathBuf, Vec<PathBuf>> = HashMap::new();

        for path in local_paths {
            let parent = path
                .parent()
                .map(|p| p.to_path_buf())
                .unwrap_or_else(|| path.clone());
            grouped.entry(parent).or_default().push(path);
        }

        let mut aggregate_error = SyncAggregateError::new(format!("Mount {} sync_paths", self.id));

        for (parent, paths) in grouped.iter() {
            if let Err(err) = self.sync_group(parent, paths, mode, None).await {
                let target_path = paths.first().cloned().unwrap_or_else(|| parent.clone());
                aggregate_error.push(target_path, err);
            }
        }

        drop(_sync_guard);
        self.apply_changed_ignore_files().await?;
        aggregate_error.into_result()
    }

    /// Queues a sync for every folder whose ignore files changed: what they now exclude leaves the
    /// cloud, and what they no longer exclude is uploaded again.
    pub(crate) async fn apply_changed_ignore_files(&self) -> Result<()> {
        let matcher = self.ignore_matcher.read().await;
        let local_paths = matcher.take_changed();
        if local_paths.is_empty() {
            return Ok(());
        }
        // Uploads that are still queued would put ignored files back in the cloud
        for task in self.task_queue.list_active_tasks()? {
            if matcher.is_match(&task.local_path) {
                self.task_queue.cancel_by_path(&task.local_path).await?;
            }
        }
        drop(matcher);
        self.command_tx
            .send(MountCommand::Sync {
                local_paths,
                mode: SyncMode::ApplyIgnoreFiles,
                user_initiated: false,
            })
            .context("failed to send sync command")
    }

    /// Deletes ignored entries from the cloud, once all of their content is on this device.
    ///
    /// shortcut: online-only files are downloaded one by one while other syncs wait, move this to
    /// the task queue if people ignore large folders that they never downloaded.
    async fn remove_ignored_from_cloud(
        &self,
        entries: Vec<(PathBuf, FileResponse)>,
        aggregate_error: &mut SyncAggregateError,
    ) -> Result<()> {
        let (drive_id, sync_root) = {
            let config = self.config.read().await;
            (Uuid::parse_str(&config.id)?, config.sync_path.clone())
        };

        let mut uris: HashMap<String, PathBuf> = HashMap::new();
        for (path, remote) in entries {
            match self.keep_on_device(&path, &remote, &sync_root, &drive_id).await {
                Ok(()) => {
                    mark_excluded(&path);
                    uris.insert(remote.path, path);
                }
                Err(err) => {
                    tracing::error!(target: "drive::sync", id = %self.id, path = %path.display(), error = ?err, "Ignored entry stays in the cloud, it is not fully on this device");
                    self.record_deletion(REMOVED_FROM_CLOUD, &path, Some(format!("{err:#}")));
                    aggregate_error.push(path, err);
                }
            }
        }
        if uris.is_empty() {
            return Ok(());
        }

        let result = self
            .cr_client
            .delete_files(&DeleteFileService {
                uris: uris.keys().cloned().collect(),
                unlink: None,
                skip_soft_delete: None,
            })
            .await;
        // Some entries can fail while the others are deleted
        let failed: HashSet<String> = match &result {
            Ok(_) => HashSet::new(),
            Err(ApiError::BatchError {
                aggregated_errors: Some(errors),
                ..
            }) => errors.keys().cloned().collect(),
            Err(_) => uris.keys().cloned().collect(),
        };
        let mut removed = Vec::new();
        for (uri, path) in uris {
            if failed.contains(&uri) {
                let err = anyhow::anyhow!("failed to delete from the cloud: {:?}", result.as_ref().err());
                self.record_deletion(REMOVED_FROM_CLOUD, &path, Some(err.to_string()));
                aggregate_error.push(path, err);
            } else {
                tracing::info!(target: "drive::sync", id = %self.id, path = %path.display(), "Removed ignored entry from the cloud");
                self.record_deletion(REMOVED_FROM_CLOUD, &path, None);
                removed.push(path);
            }
        }
        self.update_inventory_for_deletions(&removed)
    }

    /// Downloads whatever is still online-only, then turns everything into regular files. Otherwise
    /// a later sync would see placeholders without a remote file and delete them.
    async fn keep_on_device(
        &self,
        path: &PathBuf,
        remote: &FileResponse,
        sync_root: &PathBuf,
        drive_id: &Uuid,
    ) -> Result<()> {
        if self.ignore_matcher.read().await.is_excluded(path) {
            anyhow::bail!("{} is not synced to this device", path.display());
        }
        let remote_is_dir = remote.file_type == file_type::FOLDER;
        let mut local = LocalFileInfo::from_path(path)?;
        if !local.exists {
            CrPlaceholder::new(path.clone(), sync_root.clone(), *drive_id)
                .with_remote_file(remote)
                .commit(self.inventory.clone())?;
            local = LocalFileInfo::from_path(path)?;
        }
        if local.is_directory != remote_is_dir {
            anyhow::bail!("{} is a file on one side and a folder on the other", path.display());
        }

        if remote_is_dir {
            if local.partial_on_disk() {
                mark_folder_populated(path).context("failed to mark folder as populated")?;
            }
            let (_, children) = self.list_remote_children(path).await?;
            for (child, remote) in &children {
                Box::pin(self.keep_on_device(child, remote, sync_root, drive_id)).await?;
            }
        } else if local.partial_on_disk() && local.file_size != Some(0) {
            hydrate_file(path.clone()).await?;
        }

        if local.is_placeholder() {
            OpenOptions::new()
                .write_access()
                .exclusive()
                .open_with_retry(path)
                .await
                .and_then(|mut placeholder| placeholder.revert())
                .with_context(|| format!("failed to detach {} from the cloud", path.display()))?;
        }
        Ok(())
    }

    /// Adds a finished entry to the recent activity in the tray popup.
    pub(crate) fn record_deletion(&self, kind: &str, path: &Path, error: Option<String>) {
        let mut record = NewTaskRecord::new(
            Uuid::new_v4(),
            self.id.clone(),
            kind,
            path.to_string_lossy(),
        )
        .with_status(match error {
            None => TaskStatus::Completed,
            Some(_) => TaskStatus::Failed,
        })
        .with_progress(1.0);
        record.error = error;
        if let Err(err) = self.inventory.insert_task_if_not_exist(&record) {
            tracing::warn!(target: "drive::sync", id = %self.id, path = %path.display(), error = ?err, "Failed to record deletion");
        }
    }

    async fn sync_group(
        &self,
        parent: &PathBuf,
        paths: &[PathBuf],
        mode: SyncMode,
        prefetched_remote_files: Option<HashMap<PathBuf, FileResponse>>,
    ) -> Result<()> {
        tracing::info!(
            target: "drive::sync",
            id = %self.id,
            parent = %parent.display(),
            paths = paths.len(),
            mode = ?mode,
            prefetched = prefetched_remote_files.is_some(),
            "Queued grouped sync"
        );

        if self.is_stopped() {
            anyhow::bail!("the drive was disconnected");
        }

        let mut aggregate_error = SyncAggregateError::new(format!(
            "Mount {} sync_group({})",
            self.id,
            parent.display()
        ));

        // For sync root, directly walk to descendants
        let sync_root = {
            let config = self.config.read().await;
            config.sync_path.clone()
        };
        if paths.len() == 1 && paths[0] == sync_root {
            tracing::debug!(
                target: "drive::sync",
                id = %self.id,
                parent = %parent.display(),
                "Syncing sync root"
            );
            self.process_walk_requests(
                vec![WalkRequest {
                    path: sync_root,
                    mode,
                    reason: WalkReason::ModePropagation,
                    timing: WalkTiming::Immediate,
                }],
                &mut aggregate_error,
            )
            .await;
            return aggregate_error.into_result();
        }

        let remote_files = match prefetched_remote_files {
            Some(files) => files,
            None => self.fetch_remote_file_infos(parent, paths).await?,
        };
        tracing::debug!(
            target: "drive::sync",
            id = %self.id,
            parent = %parent.display(),
            requested = paths.len(),
            fetched = remote_files.len(),
            "Fetched remote metadata for sync group"
        );
        tracing::trace!("{:?}", remote_files);

        let local_files = self.fetch_local_file_infos(paths).await?;
        tracing::debug!(
            target: "drive::sync",
            id = %self.id,
            parent = %parent.display(),
            locals = local_files.len(),
            "Fetched local metadata for sync group"
        );
        tracing::trace!("{:?}", local_files);

        let inventory_files = self.fetch_inventory_entries(paths).await?;
        tracing::trace!("{:?}", inventory_files);

        let plan = self.build_sync_plan(
            parent,
            mode,
            paths,
            &remote_files,
            &local_files,
            &inventory_files,
        ).await;

        tracing::debug!(
            target: "drive::sync",
            id = %self.id,
            parent = %parent.display(),
            actions = plan.actions.len(),
            walks = plan.walk_requests.len(),
            "Planned sync actions"
        );
        tracing::trace!(target: "drive::sync", plan = ?plan, "Planned actions detail");

        let SyncPlan {
            actions,
            walk_requests,
            ignored,
            ..
        } = plan;
        let (immediate_walks, deferred_walks): (Vec<_>, Vec<_>) = walk_requests
            .into_iter()
            .partition(|request| request.timing == WalkTiming::Immediate);

        self.process_walk_requests(immediate_walks, &mut aggregate_error)
            .await;

        if let Err(err) = self
            .process_sync_plan_actions_list(&actions, &mut aggregate_error)
            .await
        {
            aggregate_error.push(parent.clone(), err);
        }

        if let Err(err) = self
            .remove_ignored_from_cloud(ignored, &mut aggregate_error)
            .await
        {
            aggregate_error.push(parent.clone(), err);
        }

        self.process_walk_requests(deferred_walks, &mut aggregate_error)
            .await;
        aggregate_error.into_result()
    }

    async fn process_sync_plan_actions_list(
        &self,
        actions: &[SyncAction],
        aggregate_error: &mut SyncAggregateError,
    ) -> Result<()> {
        let (drive_id, sync_root) = {
            let config = self.config.read().await;
            (Uuid::parse_str(&config.id)?, config.sync_path.clone())
        };

        for action in actions {
            self.process_action(action, &sync_root, &drive_id, aggregate_error)
                .await;
            if let SyncAction::CreatePlaceholderAndInventory { path, remote }
            | SyncAction::UpdateInventoryFromRemote { path, remote, .. } = action
                && remote.size == 0
                && is_ignore_file(path)
            {
                // A blank file has nothing to download, so no file event follows
                self.ignore_matcher.read().await.mark_changed(path);
            }
        }

        Ok(())
    }

    async fn process_action(
        &self,
        action: &SyncAction,
        sync_root: &PathBuf,
        drive_id: &Uuid,
        aggregate_error: &mut SyncAggregateError,
    ) {
        match action {
            SyncAction::CreatePlaceholderAndInventory { path, remote } => {
                let cr_placeholder =
                    CrPlaceholder::new(path.clone(), sync_root.clone(), drive_id.clone());
                if let Err(err) = cr_placeholder
                    .with_remote_file(remote)
                    .commit(self.inventory.clone())
                {
                    tracing::error!(
                        target: "drive::sync",
                        id = %self.id,
                        path = %path.display(),
                        error = ?err,
                        "Failed to create placeholder and inventory"
                    );
                    aggregate_error.push(path.clone(), err);
                }
            }
            SyncAction::UpdateInventoryFromRemote {
                path,
                remote,
                invalidate_all,
            } => {
                let cr_placeholder =
                    CrPlaceholder::new(path.clone(), sync_root.clone(), drive_id.clone());
                if let Err(err) = cr_placeholder
                    .with_invalidate_all_range(*invalidate_all)
                    .with_remote_file(remote)
                    .commit(self.inventory.clone())
                {
                    tracing::error!(
                        target: "drive::sync",
                        id = %self.id,
                        path = %path.display(),
                        error = ?err,
                        "Failed to update inventory from remote"
                    );
                    aggregate_error.push(path.clone(), err);
                }
            }
            SyncAction::QueueUpload { path, reason } => {
                tracing::info!(
                    target: "drive::sync",
                    id = %self.id,
                    path = %path.display(),
                    reason = ?reason,
                    "Queueing upload task"
                );

                if let Err(err) = self
                    .task_queue
                    .enqueue(TaskPayload::upload(path.clone()))
                    .await
                {
                    tracing::error!(
                        target: "drive::sync",
                        id = %self.id,
                        path = %path.display(),
                        error = ?err,
                        "Failed to enqueue upload task"
                    );
                    aggregate_error.push(path.clone(), anyhow::Error::from(err));
                }
            }
            SyncAction::QueueDownload { path, remote:_ } => {
                tracing::info!(
                    target: "drive::sync",
                    id = %self.id,
                    path = %path.display(),
                    "Queueing download task"
                );

                // Cancel ongoing tasks
                let _ = self.task_queue.cancel_by_path(path.clone()).await;

                if let Err(err) = self
                    .task_queue
                    .enqueue(TaskPayload::download(path.clone()))
                    .await
                {
                    tracing::error!(
                        target: "drive::sync",
                        id = %self.id,
                        path = %path.display(),
                        error = ?err,
                        "Failed to enqueue download task"
                    );
                    aggregate_error.push(path.clone(), anyhow::Error::from(err));
                }
            }
            SyncAction::Hydrate { path } => {
                // Also fails when this download is already queued. The next sync retries the rest.
                if let Err(err) = self
                    .task_queue
                    .enqueue(TaskPayload::download(path.clone()))
                    .await
                {
                    tracing::debug!(
                        target: "drive::sync",
                        id = %self.id,
                        path = %path.display(),
                        error = ?err,
                        "Hydration not queued"
                    );
                }
            }
            SyncAction::DeleteLocalAndInventory {
                path,
                skip_if_not_empty,
            } => {
                if *skip_if_not_empty {
                    // Check if folder is not empty
                    if let Ok(entries) = std::fs::read_dir(path) {
                        if entries.count() > 0 {
                            tracing::info!(
                                target: "drive::sync",
                                id = %self.id,
                                path = %path.display(),
                                "Folder is empty, skipping deletion"
                            );
                            return;
                        }
                    }
                }

                tracing::info!(
                    target: "drive::sync",
                    id = %self.id,
                    path = %path.display(),
                    "Deleting local file/folder and inventory entry"
                );

                let cr_placeholder =
                    CrPlaceholder::new(path.clone(), sync_root.clone(), drive_id.clone());
                if let Err(err) = cr_placeholder.delete_placeholder(self.inventory.clone()) {
                    tracing::error!(
                        target: "drive::sync",
                        id = %self.id,
                        path = %path.display(),
                        error = ?err,
                        "Failed to delete local file/folder and inventory entry"
                    );
                    aggregate_error.push(path.clone(), anyhow::Error::from(err));
                } else if cr_placeholder.local_file_info.exists {
                    self.record_deletion(DELETED, path, None);
                }
                self.event_blocker
                    .register_once(&EventKind::Remove(RemoveKind::Any), path.clone());
            }
            SyncAction::CreateRemoteFolderIfExist { path } => {
                if !path.exists() {
                    return;
                }
                tracing::info!(
                    target: "drive::sync",
                    id = %self.id,
                    path = %path.display(),
                    "Creating remote folder"
                );
                if let Err(err) = self
                    .task_queue
                    .enqueue(TaskPayload::upload(path.clone()))
                    .await
                {
                    tracing::error!(
                        target: "drive::sync",
                        id = %self.id,
                        path = %path.display(),
                        error = ?err,
                        "Failed to enqueue upload task"
                    );
                    aggregate_error.push(path.clone(), anyhow::Error::from(err));
                }
            }
            SyncAction::RenameLocalWithConflict { original, renamed } => {
                tracing::info!(
                    target: "drive::sync",
                    id = %self.id,
                    original = %original.display(),
                    renamed = %renamed.display(),
                    "Renaming local file to resolve conflict"
                );

                // Cancel tasks for the original path
                _ = self.task_queue.cancel_by_path(original.clone()).await;

                if let Err(err) = std::fs::rename(original, renamed) {
                    tracing::error!(
                        target: "drive::sync",
                        id = %self.id,
                        original = %original.display(),
                        renamed = %renamed.display(),
                        error = ?err,
                        "Failed to rename local file"
                    );
                    aggregate_error.push(original.clone(), anyhow::Error::from(err));
                }
            }
        }
    }

    async fn fetch_local_file_infos(
        &self,
        paths: &[PathBuf],
    ) -> Result<HashMap<PathBuf, LocalFileInfo>> {
        if paths.is_empty() {
            return Ok(HashMap::new());
        }

        let targets: Vec<PathBuf> = paths.to_vec();
        let mut entries = HashMap::with_capacity(targets.len());
        for path in targets {
            let info = LocalFileInfo::from_path(&path)?;
            entries.insert(path, info);
        }

        Ok(entries)
    }

    async fn fetch_remote_file_infos(
        &self,
        parent: &PathBuf,
        paths: &[PathBuf],
    ) -> Result<HashMap<PathBuf, FileResponse>> {
        if paths.is_empty() {
            return Ok(HashMap::new());
        }

        let (remote_base, sync_root) = {
            let config = self.config.read().await;
            (config.remote_path.clone(), config.sync_path.clone())
        };

        let mut target_remote_paths: HashMap<String, PathBuf> = HashMap::with_capacity(paths.len());
        for path in paths {
            let remote_uri =
                local_path_to_cr_uri(path.clone(), sync_root.clone(), remote_base.clone())
                    .with_context(|| format!("failed to map {} to remote uri", path.display()))?;
            target_remote_paths.insert(remote_uri.to_string(), path.clone());
        }

        let parent_remote_uri =
            local_path_to_cr_uri(parent.clone(), sync_root.clone(), remote_base.clone())
                .with_context(|| {
                    format!("failed to map parent {} to remote uri", parent.display())
                })?;
        let parent_uri_str = parent_remote_uri.to_string();

        let mut remote_entries: HashMap<PathBuf, FileResponse> =
            HashMap::with_capacity(paths.len());
        let mut remaining: HashSet<String> = target_remote_paths.keys().cloned().collect();
        let mut previous_response = None;

        while !remaining.is_empty() {
            let response = match self
                .cr_client
                .list_files_all(
                    previous_response.as_ref(),
                    parent_uri_str.as_str(),
                    REMOTE_PAGE_SIZE,
                )
                .await
            {
                Ok(resp) => resp,
                Err(ApiError::ApiError { code, .. })
                    if code == ErrorCode::ParentNotExist as i32 =>
                {
                    tracing::debug!(
                        target: "drive::sync",
                        id = %self.id,
                        parent = %parent.display(),
                        "Remote parent directory missing during fetch"
                    );
                    return Ok(HashMap::new());
                }
                Err(err) => {
                    return Err(err.into());
                }
            };

            for file in &response.res.files {
                if let Some(local_path) = target_remote_paths.get(&file.path) {
                    if remote_entries.contains_key(local_path) {
                        continue;
                    }
                    remote_entries.insert(local_path.clone(), file.clone());
                    remaining.remove(&file.path);
                }
            }

            let has_more = response.more && !remaining.is_empty();
            previous_response = Some(response);

            if !has_more {
                break;
            }
        }

        if !remaining.is_empty() {
            for missing in remaining {
                if let Some(local_path) = target_remote_paths.get(&missing) {
                    tracing::warn!(
                        target: "drive::sync",
                        id = %self.id,
                        path = %local_path.display(),
                        remote_path = %missing,
                        "Remote entry missing during sync"
                    );
                }
            }
        }

        Ok(remote_entries)
    }

    async fn fetch_inventory_entries(
        &self,
        paths: &[PathBuf],
    ) -> Result<HashMap<PathBuf, FileMetadata>> {
        if paths.is_empty() {
            return Ok(HashMap::new());
        }

        let mut targets: Vec<(PathBuf, String)> = Vec::with_capacity(paths.len());
        for path in paths {
            match path.to_str() {
                Some(path_str) => targets.push((path.clone(), path_str.to_string())),
                None => {
                    tracing::warn!(
                        target: "drive::sync",
                        id = %self.id,
                        path = %path.display(),
                        "Unable to convert path to UTF-8 for inventory lookup"
                    );
                }
            }
        }

        if targets.is_empty() {
            return Ok(HashMap::new());
        }

        let inventory = self.inventory.clone();
        let entries = task::spawn_blocking(move || -> Result<HashMap<PathBuf, FileMetadata>> {
            let mut results = HashMap::with_capacity(targets.len());
            for (path_buf, path_str) in targets {
                match inventory.query_by_path(&path_str)? {
                    Some(entry) => {
                        results.insert(path_buf, entry);
                    }
                    None => {}
                }
            }
            Ok(results)
        })
        .await??;

        Ok(entries)
    }

    async fn build_sync_plan(
        &self,
        _parent: &PathBuf,
        mode: SyncMode,
        paths: &[PathBuf],
        remote_files: &HashMap<PathBuf, FileResponse>,
        local_files: &HashMap<PathBuf, LocalFileInfo>,
        inventory_entries: &HashMap<PathBuf, FileMetadata>,
    ) -> SyncPlan {
        let mut plan = SyncPlan {
            download_all: self.config.read().await.disable_virtual_files,
            ..Default::default()
        };
        let matcher = self.ignore_matcher.read().await;

        for path in paths {
            let remote = remote_files.get(path);
            let local_info = local_files
                .get(path)
                .cloned()
                .unwrap_or_else(LocalFileInfo::missing);
            let is_dir = local_info.is_directory
                || remote.is_some_and(|file| file.file_type == file_type::FOLDER);
            if matcher.is_match_as(path, is_dir) {
                tracing::trace!(
                    target: "drive::sync",
                    id = %self.id,
                    path = %path.display(),
                    "Skipping ignored path in sync plan"
                );
                mark_excluded(path);
                if let Some(remote) = remote
                    && mode == SyncMode::ApplyIgnoreFiles
                    && local_info.exists
                    && matcher.is_match_by_file(path, is_dir)
                {
                    plan.ignored.push((path.clone(), remote.clone()));
                } else if remote.is_some()
                    && mode != SyncMode::ApplyIgnoreFiles
                    && local_info.is_directory
                    && inventory_entries.contains_key(path)
                    && let Some(file) = unsynced_ignore_file(path)
                {
                    // This folder was synced, and got its ignore file while the app was closed
                    matcher.mark_changed(&file);
                }
                continue;
            }
            clear_excluded(path, &local_info);
            if mode != SyncMode::ApplyIgnoreFiles
                && local_info.exists
                && !local_info.in_sync()
                && is_ignore_file(path)
            {
                // Added while the app was closed, so there was no file event for it
                matcher.mark_changed(path);
            }
            let inventory = inventory_entries.get(path);
            self.plan_entry_actions(path, mode, remote, &local_info, inventory, &mut plan);
        }

        plan
    }

    fn plan_entry_actions(
        &self,
        path: &PathBuf,
        mode: SyncMode,
        remote: Option<&FileResponse>,
        local: &LocalFileInfo,
        inventory: Option<&FileMetadata>,
        plan: &mut SyncPlan,
    ) {
        match (remote, local.exists) {
            (Some(remote_entry), true) => self.plan_entry_with_remote_and_local(
                path,
                mode,
                remote_entry,
                local,
                inventory,
                plan,
            ),
            (Some(remote_entry), false) => self.plan_create(path, remote_entry, plan),
            (None, true) => {
                self.plan_entry_with_local_only(path, mode, local, inventory, plan);
            }
            (None, false) => {}
        }
    }

    /// Plans an entry that is missing locally, with its content if that has to be on disk.
    fn plan_create(&self, path: &PathBuf, remote: &FileResponse, plan: &mut SyncPlan) {
        plan.actions
            .push(SyncAction::CreatePlaceholderAndInventory {
                path: path.clone(),
                remote: remote.clone(),
            });
        if remote.file_type == file_type::FOLDER {
            if plan.download_all {
                self.insert_walk_request(
                    path.clone(),
                    SyncMode::FullHierarchy,
                    WalkReason::ModePropagation,
                    WalkTiming::Deferred,
                    plan,
                );
            }
        } else if remote.size > 0 && plan.keeps_local(path) {
            plan.actions.push(SyncAction::Hydrate { path: path.clone() });
        }
    }

    fn plan_entry_with_remote_and_local(
        &self,
        path: &PathBuf,
        mode: SyncMode,
        remote: &FileResponse,
        local: &LocalFileInfo,
        inventory: Option<&FileMetadata>,
        plan: &mut SyncPlan,
    ) {
        let remote_is_dir = remote.file_type == file_type::FOLDER;

        if local.is_directory != remote_is_dir {
            if local.is_placeholder() && local.partial_on_disk() {
                plan.actions.push(SyncAction::DeleteLocalAndInventory {
                    path: path.clone(),
                    skip_if_not_empty: false,
                });
            } else {
                let conflict_path = generate_conflict_path(path);
                plan.actions.push(SyncAction::RenameLocalWithConflict {
                    original: path.clone(),
                    renamed: conflict_path,
                });
            }

            self.plan_create(path, remote, plan);
            return;
        }

        let remote_etag = remote.primary_entity.as_deref().unwrap_or("");
        let etag_match = inventory
            .map(|entry| entry.etag == remote_etag)
            .unwrap_or(false);
        let modify_date_match = inventory
            .and_then(|entry| {
                remote
                    .updated_at
                    .parse::<DateTime<Utc>>()
                    .ok()
                    .map(|updated_at| updated_at.timestamp() == entry.updated_at)
            })
            .unwrap_or(false);

        if remote_is_dir {
            if !etag_match || !modify_date_match {
                plan.actions.push(SyncAction::UpdateInventoryFromRemote {
                    path: path.clone(),
                    remote: remote.clone(),
                    invalidate_all: false,
                });
            }
            self.maybe_enqueue_walk_for_directory(path, mode, local, false, false, plan);
            return;
        }

        // Nobody reported an edit that was made while the app was closed
        let edited = !local.is_placeholder() || !local.in_sync();
        if !etag_match || !modify_date_match || edited {
            self.plan_file_actions(path, remote, local, inventory, plan);
        } else if local.partial_on_disk()
            && local.file_size != Some(0)
            && plan.keeps_local(path)
        {
            plan.actions.push(SyncAction::Hydrate { path: path.clone() });
        }
    }

    fn plan_entry_with_local_only(
        &self,
        path: &PathBuf,
        mode: SyncMode,
        local: &LocalFileInfo,
        _inventory: Option<&FileMetadata>,
        plan: &mut SyncPlan,
    ) {
        if !local.exists {
            return;
        }

        if local.is_directory {
            // A regular folder was never in the cloud, so it must not be deleted.
            let is_placeholder = local.is_placeholder();
            if is_placeholder && local.partial_on_disk() {
                plan.actions.push(SyncAction::DeleteLocalAndInventory {
                    path: path.clone(),
                    skip_if_not_empty: false,
                });
                return;
            }

            self.maybe_enqueue_walk_for_directory(path, mode, local, true, true, plan);
            if is_placeholder {
                plan.actions.push(SyncAction::DeleteLocalAndInventory {
                    path: path.clone(),
                    skip_if_not_empty: true,
                });
            }
            plan.actions
                .push(SyncAction::CreateRemoteFolderIfExist { path: path.clone() });
            return;
        }

        if local.is_placeholder() && local.in_sync() {
            plan.actions.push(SyncAction::DeleteLocalAndInventory {
                path: path.clone(),
                skip_if_not_empty: false,
            });
            return;
        }

        // TODO: search queue if not exist:
        plan.actions.push(SyncAction::QueueUpload {
            path: path.clone(),
            reason: UploadReason::RemoteMissing,
        });
    }

    fn plan_file_actions(
        &self,
        path: &PathBuf,
        remote: &FileResponse,
        local: &LocalFileInfo,
        inventory: Option<&FileMetadata>,
        plan: &mut SyncPlan,
    ) {
        if !local.is_placeholder() || !local.in_sync() {
            let conflicting =
                inventory.is_some_and(|inv| inv.conflict_state == Some(ConflictState::Pending));
            if !conflicting {
                plan.actions.push(SyncAction::QueueUpload {
                    path: path.clone(),
                    reason: UploadReason::RemoteMismatch,
                });
            }
            return;
        }

        let pinned = local.pinned();
        if pinned == PinState::Pinned {
            plan.actions.push(SyncAction::QueueDownload {
                path: path.clone(),
                remote: remote.clone(),
            });
        } else {
            let keeps_local = plan.keeps_local(path);
            plan.actions.push(SyncAction::UpdateInventoryFromRemote {
                path: path.clone(),
                remote: remote.clone(),
                // An interrupted hydration can leave ranges of the old version, so drop those too
                // before the new version is filled in.
                invalidate_all: keeps_local || !local.partial_on_disk(),
            });
            if keeps_local && remote.size > 0 {
                plan.actions.push(SyncAction::Hydrate { path: path.clone() });
            }
        }
    }

    fn maybe_enqueue_walk_for_directory(
        &self,
        path: &PathBuf,
        parent_mode: SyncMode,
        local: &LocalFileInfo,
        force_diff: bool,
        immediate: bool,
        plan: &mut SyncPlan,
    ) {
        if !local.is_directory {
            return;
        }

        let timing = if immediate {
            WalkTiming::Immediate
        } else {
            WalkTiming::Deferred
        };

        if matches!(
            parent_mode,
            SyncMode::FullHierarchy | SyncMode::ApplyIgnoreFiles | SyncMode::PathAndFirstLayer
        ) && (plan.download_all || local.is_folder_populated() || !local.is_placeholder())
        {
            let mode = next_child_mode(parent_mode);
            self.insert_walk_request(
                path.clone(),
                mode,
                WalkReason::ModePropagation,
                timing,
                plan,
            );
            return;
        }

        if force_diff && parent_mode == SyncMode::PathOnly {
            self.insert_walk_request(
                path.clone(),
                SyncMode::PathOnly,
                WalkReason::DiffTriggered,
                timing,
                plan,
            );
        }
    }

    fn insert_walk_request(
        &self,
        path: PathBuf,
        mode: SyncMode,
        reason: WalkReason,
        timing: WalkTiming,
        plan: &mut SyncPlan,
    ) {
        if plan
            .walk_requests
            .iter()
            .any(|request| request.path == path && request.mode == mode)
        {
            return;
        }

        plan.walk_requests.push(WalkRequest {
            path,
            mode,
            reason,
            timing,
        });
    }

    async fn process_walk_requests(
        &self,
        requests: Vec<WalkRequest>,
        aggregate_error: &mut SyncAggregateError,
    ) {
        for walk in requests {
            match self.collect_child_targets(&walk.path).await {
                Ok(result) => {
                    if result.paths.is_empty() {
                        tracing::trace!(
                            target: "drive::sync",
                            id = %self.id,
                            path = %walk.path.display(),
                            timing = ?walk.timing,
                            "Skipping walk, no children discovered"
                        );
                        continue;
                    }

                    tracing::debug!(
                        target: "drive::sync",
                        id = %self.id,
                        directory = %walk.path.display(),
                        reason = ?walk.reason,
                        next_mode = ?walk.mode,
                        children = result.paths.len(),
                        timing = ?walk.timing,
                        "Walking child directory"
                    );

                    let prefetched = if result.remote_files.is_empty() {
                        None
                    } else {
                        Some(result.remote_files)
                    };
                    let child_future =
                        Box::pin(self.sync_group(&walk.path, &result.paths, walk.mode, prefetched));
                    if let Err(err) = child_future.await {
                        tracing::error!(
                            target: "drive::sync",
                            id = %self.id,
                            directory = %walk.path.display(),
                            error = %err,
                            timing = ?walk.timing,
                            "Failed to walk child directory"
                        );
                        aggregate_error.push(walk.path.clone(), err);
                    }
                }
                Err(err) => {
                    tracing::warn!(
                        target: "drive::sync",
                        id = %self.id,
                        directory = %walk.path.display(),
                        error = %err,
                        timing = ?walk.timing,
                        "Failed to enumerate child directory"
                    );
                    aggregate_error.push(walk.path.clone(), err);
                }
            }
        }
    }

    async fn collect_child_targets(&self, directory: &PathBuf) -> Result<CollectChildResult> {
        let (remote_children, remote_files) = self.list_remote_children(directory).await?;

        let download_all = self.config.read().await.disable_virtual_files;
        if download_all && LocalFileInfo::from_path(directory)?.partial_on_disk() {
            // This sync creates the children, so Windows must not request them on first access.
            if let Err(err) = mark_folder_populated(directory) {
                tracing::warn!(
                    target: "drive::sync",
                    id = %self.id,
                    directory = %directory.display(),
                    error = %err,
                    "Failed to mark folder as populated"
                );
            }
        }

        let dir_clone = directory.clone();
        let mut children = Vec::new();
        match fs::read_dir(&dir_clone) {
            Ok(entries) => {
                for entry in entries.flatten() {
                    children.push(entry.path());
                }
            }
            Err(err) if err.kind() == io::ErrorKind::NotFound => {}
            Err(err) => {
                return Err(err).context(format!(
                    "failed to enumerate local directory {}",
                    dir_clone.display()
                ));
            }
        };

        let matcher = self.ignore_matcher.read().await;
        let mut dedup: HashSet<PathBuf> = HashSet::new();
        for child in children.into_iter().chain(remote_children.into_iter()) {
            let ignored = match remote_files.get(&child) {
                // Kept when an ignore file excludes it, the sync plan decides what happens to it
                Some(file) => {
                    let is_dir = file.file_type == file_type::FOLDER;
                    matcher.is_match_as(&child, is_dir) && !matcher.is_match_by_file(&child, is_dir)
                }
                None => matcher.is_match(&child),
            };
            if ignored {
                tracing::trace!(
                    target: "drive::sync",
                    id = %self.id,
                    path = %child.display(),
                    "Skipping ignored path during child collection"
                );
                mark_excluded(&child);
                continue;
            }
            dedup.insert(child);
        }
        drop(matcher);

        Ok(CollectChildResult {
            paths: dedup.into_iter().collect(),
            remote_files,
        })
    }

    /// Lists remote children and returns both the local paths and the file info map.
    async fn list_remote_children(
        &self,
        directory: &PathBuf,
    ) -> Result<(Vec<PathBuf>, HashMap<PathBuf, FileResponse>)> {
        let (remote_base, sync_root) = {
            let config = self.config.read().await;
            (config.remote_path.clone(), config.sync_path.clone())
        };

        let remote_dir_uri =
            match local_path_to_cr_uri(directory.clone(), sync_root.clone(), remote_base.clone()) {
                Ok(uri) => uri,
                Err(err) => {
                    tracing::warn!(
                        target: "drive::sync",
                        id = %self.id,
                        path = %directory.display(),
                        error = %err,
                        "Failed to map local directory to remote URI while walking"
                    );
                    return Ok((Vec::new(), HashMap::new()));
                }
            };
        let remote_dir_uri_str = remote_dir_uri.to_string();

        let remote_base_uri = match CrUri::new(&remote_base) {
            Ok(uri) => uri,
            Err(err) => {
                tracing::warn!(
                    target: "drive::sync",
                    id = %self.id,
                    remote_base = %remote_base,
                    error = %err,
                    "Failed to parse remote base URI while walking"
                );
                return Ok((Vec::new(), HashMap::new()));
            }
        };

        let mut previous_response = None;
        let mut children = Vec::new();
        let mut remote_files: HashMap<PathBuf, FileResponse> = HashMap::new();

        loop {
            let response = match self
                .cr_client
                .list_files_all(
                    previous_response.as_ref(),
                    remote_dir_uri_str.as_str(),
                    REMOTE_PAGE_SIZE,
                )
                .await
            {
                Ok(resp) => resp,
                Err(ApiError::ApiError { code, .. })
                    if code == ErrorCode::ParentNotExist as i32 =>
                {
                    tracing::debug!(
                        target: "drive::sync",
                        id = %self.id,
                        directory = %directory.display(),
                        "Remote directory missing during walk"
                    );
                    return Ok((Vec::new(), HashMap::new()));
                }
                Err(err) => {
                    return Err(err.into());
                }
            };

            for file in &response.res.files {
                if is_symbolic_link(file) {
                    continue;
                }

                match CrUri::new(&file.path).and_then(|file_uri| {
                    remote_path_to_local_relative_path(&file_uri, &remote_base_uri)
                }) {
                    Ok(relative) => {
                        let mut local_path = sync_root.clone();
                        local_path.push(relative);
                        if local_path
                            .parent()
                            .map(|p| p == directory.as_path())
                            .unwrap_or(false)
                        {
                            children.push(local_path.clone());
                            remote_files.insert(local_path, file.clone());
                        }
                    }
                    Err(err) => {
                        tracing::warn!(
                            target: "drive::sync",
                            id = %self.id,
                            remote_path = %file.path,
                            error = %err,
                            "Failed to map remote child to local path"
                        );
                    }
                }
            }

            if !response.more {
                break;
            }

            previous_response = Some(response);
        }

        Ok((children, remote_files))
    }
}
