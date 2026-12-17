//! Which folders sync where: choosing them, and coping with the ones on disks that come and go.

use super::DriveManager;
use crate::{
    cfapi::root::SyncRootId,
    drive::mounts::{DriveConfig, Mount},
    drive::sync::is_symbolic_link,
    inventory::{TaskStatus, TaskUpdate},
    tasks::remove_leftover_downloads,
};
use anyhow::{Context, Result, bail};
use cloudreve_api::{
    api::explorer::ExplorerApiExt,
    models::{explorer::file_type, uri::CrUri},
};
use std::{
    path::{Component, Path, PathBuf},
    sync::{Arc, mpsc::Sender},
    time::{Duration, Instant},
};
use uuid::Uuid;
use widestring::{U16CStr, U16CString};
use windows::{
    Win32::{
        Storage::FileSystem::{
            GetDriveTypeW, GetLogicalDrives, GetVolumeInformationW, GetVolumePathNameW,
        },
        System::{
            Diagnostics::Debug::{SEM_FAILCRITICALERRORS, SetErrorMode},
            WindowsProgramming::DRIVE_REMOTE,
        },
    },
    core::PCWSTR,
};

/// How long to wait after a drive could not be started
pub(super) const RETRY: Duration = Duration::from_secs(60);
/// How long Windows gets to finish ejecting a disk
const EJECTING: Duration = Duration::from_secs(15);

pub(super) struct Offline {
    config: DriveConfig,
    retry_at: Instant,
}

impl DriveManager {
    pub(super) fn set_offline(&self, config: DriveConfig, wait: Duration) {
        let retry_at = Instant::now() + wait;
        self.offline
            .lock()
            .unwrap()
            .insert(config.id.clone(), Offline { config, retry_at });
    }

    pub(super) fn offline_configs(&self) -> Vec<DriveConfig> {
        let offline = self.offline.lock().unwrap();
        offline.values().map(|drive| drive.config.clone()).collect()
    }

    pub(super) async fn remove_offline(&self, id: &str) -> Result<Option<DriveConfig>> {
        let Some(drive) = self.offline.lock().unwrap().remove(id) else {
            return Ok(None);
        };
        if let Some(sync_root_id) = &drive.config.sync_root_id
            && let Err(e) = sync_root_id.unregister()
        {
            tracing::warn!(target: "drive::manager", drive_id = id, error = %e, "Failed to unregister sync root");
        }
        self.inventory.nuke_drive(id)?;
        self.broadcast_if_no_drive().await;
        Ok(Some(drive.config))
    }

    pub(super) async fn broadcast_if_no_drive(&self) {
        if self.drives.read().await.is_empty() && self.offline.lock().unwrap().is_empty() {
            self.event_broadcaster.no_drive();
        }
    }

    /// Pauses drives whose sync folder disappears, and continues them once it is back.
    pub(super) async fn watch_folders(self: Arc<Self>) {
        // Otherwise Windows shows a message box for every empty card reader
        unsafe { SetErrorMode(SEM_FAILCRITICALERRORS) };
        loop {
            tokio::time::sleep(Duration::from_secs(2)).await;
            let _changing = self.changing.lock().await;

            let mounts: Vec<Arc<Mount>> = self.drives.read().await.values().cloned().collect();
            for mount in mounts {
                if mount.disk_was_pulled() || !mount.get_sync_path().await.is_dir() {
                    tracing::warn!(target: "drive::manager", drive_id = %mount.id, "Sync folder disappeared, waiting for it");
                    self.pause(&mount, Duration::ZERO).await;
                }
            }

            let now = Instant::now();
            let due: Vec<DriveConfig> = {
                let offline = self.offline.lock().unwrap();
                offline
                    .values()
                    .filter(|drive| drive.retry_at <= now)
                    .map(|drive| drive.config.clone())
                    .collect()
            };
            for config in due {
                if let Some(path) = locate(&config)
                    && let Err(e) = self.resume(config.clone(), path).await
                {
                    tracing::error!(target: "drive::manager", drive_id = %config.id, error = ?e, "Failed to continue drive");
                    self.set_offline(config, RETRY);
                }
            }
        }
    }

    async fn pause(&self, mount: &Arc<Mount>, wait: Duration) {
        // First in one list, then out of the other, so saving the settings never misses it
        self.set_offline(mount.get_config().await, wait);
        self.drives.write().await.remove(&mount.id);
        mount.stop().await;
    }

    async fn resume(&self, mut config: DriveConfig, path: PathBuf) -> Result<()> {
        tracing::info!(target: "drive::manager", drive_id = %config.id, path = %path.display(), "Sync folder is back");
        if path != config.sync_path {
            // The same disk with another drive letter. The next sync queues what is still needed.
            let name = |path: &Path| path.to_string_lossy().into_owned();
            self.inventory.rename_path(&name(&config.sync_path), &name(&path))?;
            let active = [TaskStatus::Pending, TaskStatus::Running];
            for task in self.inventory.list_tasks(Some(&config.id), Some(&active))? {
                self.inventory.update_task(
                    &task.id,
                    TaskUpdate { status: Some(TaskStatus::Cancelled), ..Default::default() },
                )?;
            }
            config.sync_path = path;
            self.set_offline(config.clone(), RETRY);
        }
        if let Some(parent) = config.sync_path.parent() {
            let mut in_use = false;
            for mount in self.drives.read().await.values() {
                in_use |= mount.get_sync_path().await.parent() == Some(parent);
            }
            if !in_use {
                remove_leftover_downloads(parent);
            }
        }
        let id = self.add_drive(config).await?;
        self.offline.lock().unwrap().remove(&id);
        self.persist().await
    }

    /// Closes everything in the sync folder, because its disk is being ejected.
    pub(super) async fn let_go(&self, id: &str, done: Sender<()>) {
        let _changing = self.changing.lock().await;
        let mount = self.get_drive(id).await;
        if let Some(mount) = &mount {
            tracing::info!(target: "drive::manager", drive_id = id, "Disk is being ejected");
            self.pause(mount, EJECTING).await;
            // The file watcher closes the folder from its own thread
            tokio::time::sleep(Duration::from_millis(500)).await;
        }
        let _ = done.send(());
    }

    /// Names of the folders in a cloud folder. `path` is relative to the drive's cloud folder, or to
    /// all files of the account.
    pub async fn list_cloud_folders(&self, id: &str, path: &str, whole_account: bool) -> Result<Vec<String>> {
        let mount = self.get_drive(id).await.context("Drive not found")?;
        let uri = if whole_account {
            cloud_uri(ACCOUNT, path)?
        } else {
            cloud_uri(&mount.get_config().await.remote_path, path)?
        };
        let mut names = Vec::new();
        let mut page = None;
        loop {
            let response = mount.cr_client.list_files_all(page.as_ref(), &uri, 1000).await?;
            names.extend(
                response
                    .res
                    .files
                    .iter()
                    .filter(|file| file.file_type == file_type::FOLDER && !is_symbolic_link(file))
                    .map(|file| file.name.clone()),
            );
            if !response.more {
                break;
            }
            page = Some(response);
        }
        names.sort_by_key(|name| name.to_lowercase());
        Ok(names)
    }

    pub async fn get_excluded_folders(&self, id: &str) -> Result<Vec<String>> {
        let mount = self.get_drive(id).await.context("Drive not found")?;
        Ok(mount.get_config().await.excluded_folders)
    }

    pub async fn set_excluded_folders(&self, id: &str, folders: Vec<String>) -> Result<()> {
        let mount = self.get_drive(id).await.context("Drive not found")?;
        let before = mount.set_excluded_folders(folders).await;
        // Saved first, so that closing the app halfway does not matter
        self.persist().await?;
        tokio::spawn(async move {
            if let Err(e) = mount.apply_excluded_folders(before).await {
                tracing::error!(target: "drive::manager", drive_id = %mount.id, error = ?e, "Failed to apply the chosen folders");
            }
        });
        Ok(())
    }

    /// Sync one more cloud folder of the account that `id` is signed in to. The server keeps a login
    /// valid after it was renewed, so both drives can go on with it separately.
    pub async fn add_synced_folder(&self, id: &str, name: String, remote_path: &str, sync_path: PathBuf) -> Result<String> {
        self.check_new_folder(&sync_path).await?;
        let source = self.get_drive(id).await.context("Drive not found")?.get_config().await;
        let id = self
            .add_drive(DriveConfig {
                id: Uuid::new_v4().to_string(),
                name,
                instance_url: source.instance_url,
                remote_path: cloud_uri(ACCOUNT, remote_path)?,
                credentials: source.credentials,
                sync_path,
                icon_path: source.icon_path,
                raw_icon_path: source.raw_icon_path,
                enabled: true,
                user_id: source.user_id,
                ..Default::default()
            })
            .await?;
        self.persist().await?;
        Ok(id)
    }

    /// Whether a new drive can use this local folder
    pub async fn check_new_folder(&self, path: &Path) -> Result<()> {
        let mut used: Vec<PathBuf> = self.offline_configs().into_iter().map(|config| config.sync_path).collect();
        for mount in self.drives.read().await.values() {
            used.push(mount.get_sync_path().await);
        }
        if let Some(used) = used.iter().find(|used| overlaps(used, path)) {
            bail!(t!("localPathOverlaps", "path" => used.display()).to_string());
        }
        if let Some(format) = unsupported_format(path) {
            bail!(t!("diskFormatNotSupported", "format" => format).to_string());
        }
        Ok(())
    }
}

const ACCOUNT: &str = "cloudreve://my";

fn cloud_uri(base: &str, path: &str) -> Result<String> {
    let mut uri = CrUri::new(base)?;
    let parts: Vec<&str> = path.split('/').filter(|part| !part.is_empty()).collect();
    if !parts.is_empty() {
        uri.join(&parts);
    }
    Ok(uri.to_string())
}

/// Where the sync folder is now, if it is there. External disks can get another drive letter, and
/// another disk with a folder of the same name can have the old one.
fn locate(config: &DriveConfig) -> Option<PathBuf> {
    let path = &config.sync_path;
    let Some(id) = &config.sync_root_id else {
        return path.is_dir().then(|| path.clone());
    };
    let found = |path: &Path, id: &SyncRootId| path.is_dir() && id.is_registered_at(path);
    if found(path, id) {
        return Some(path.clone());
    }
    let letters = unsafe { GetLogicalDrives() };
    (b'A'..=b'Z')
        .filter(|letter| letters & (1 << (letter - b'A')) != 0)
        .filter_map(|letter| with_letter(path, letter as char))
        .find(|path| found(path, id))
}

fn with_letter(path: &Path, letter: char) -> Option<PathBuf> {
    let mut components = path.components();
    let Some(Component::Prefix(_)) = components.next() else {
        return None;
    };
    Some(Path::new(&format!("{letter}:")).join(components.as_path()))
}

fn overlaps(a: &Path, b: &Path) -> bool {
    let lower = |path: &Path| PathBuf::from(path.to_string_lossy().replace('/', "\\").to_lowercase());
    let (a, b) = (lower(a), lower(b));
    a.starts_with(&b) || b.starts_with(&a)
}

/// The format of the disk if Windows cannot sync to it. Only NTFS has what it needs.
fn unsupported_format(path: &Path) -> Option<String> {
    let path = U16CString::from_os_str(path).ok()?;
    let mut root = [0u16; 512];
    let mut format = [0u16; 64];
    unsafe {
        GetVolumePathNameW(PCWSTR(path.as_ptr()), &mut root).ok()?;
        if GetDriveTypeW(PCWSTR(root.as_ptr())) == DRIVE_REMOTE {
            return Some("network".into());
        }
        GetVolumeInformationW(PCWSTR(root.as_ptr()), None, None, None, None, Some(&mut format)).ok()?;
    }
    let format = U16CStr::from_slice_truncate(&format).ok()?.to_string_lossy();
    (format != "NTFS").then_some(format)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_paths() {
        let path = |path: &str| PathBuf::from(path);
        assert_eq!(with_letter(&path("E:\\Cloud\\A"), 'F').unwrap(), path("F:\\Cloud\\A"));
        assert_eq!(with_letter(&path("Cloud"), 'F'), None);
        assert!(overlaps(&path("C:\\a"), &path("c:/A/b")) && overlaps(&path("C:\\a\\b\\"), &path("C:\\a")));
        assert!(!overlaps(&path("C:\\a"), &path("C:\\ab")) && !overlaps(&path("C:\\a"), &path("D:\\a")));
        assert_eq!(cloud_uri(ACCOUNT, "").unwrap(), ACCOUNT);
        assert_eq!(cloud_uri("cloudreve://my/x", "/a b/c").unwrap(), "cloudreve://my/x/a%20b/c");
        assert_eq!(unsupported_format(&std::env::temp_dir()), None);
    }
}
