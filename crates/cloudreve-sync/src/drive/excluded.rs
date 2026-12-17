//! Folders that are only kept in the cloud, chosen per drive in the settings.

use super::{commands::ManagerCommand, commands::MountCommand, mounts::Mount, sync::SyncMode};
use crate::{cfapi::placeholder::LocalFileInfo, utils::toast};
use anyhow::Result;
use std::{
    collections::HashSet,
    fs,
    path::{Path, PathBuf},
    time::{Duration, Instant},
};

/// Folder paths in one form, without those that are inside another one.
fn normalize(folders: Vec<String>) -> Vec<String> {
    let mut folders: Vec<String> = folders
        .iter()
        .map(|folder| folder.replace('\\', "/").trim_matches('/').to_string())
        .filter(|folder| !folder.is_empty())
        .collect();
    folders.sort_by_key(|folder| folder.len());
    let mut kept: Vec<String> = Vec::new();
    for folder in folders {
        if !kept.iter().any(|parent| renamed(&folder, parent, "").is_some()) {
            kept.push(folder);
        }
    }
    kept
}

/// What `folder` is called after `from` was renamed to `to`, if that is the folder or one above it.
fn renamed(folder: &str, from: &str, to: &str) -> Option<String> {
    let rest = folder.get(from.len()..)?;
    (folder[..from.len()].to_lowercase() == from.to_lowercase()
        && (rest.is_empty() || rest.starts_with('/')))
    .then(|| format!("{to}{rest}"))
}

fn to_path(root: &Path, folder: &str) -> PathBuf {
    root.join(folder.split('/').collect::<PathBuf>())
}

/// Deletes what is safely in the cloud too, and returns how many other files stay.
fn remove_synced(path: &Path, removed: &mut Vec<String>) -> usize {
    // Deleting through a link would delete what it points to
    if fs::symlink_metadata(path).is_ok_and(|metadata| metadata.file_type().is_symlink()) {
        return 1;
    }
    let Ok(info) = LocalFileInfo::from_path(path) else {
        return 1;
    };
    if !info.exists {
        return 0;
    }
    if !info.is_directory {
        if !info.is_placeholder() || !info.in_sync() || fs::remove_file(path).is_err() {
            return 1;
        }
        removed.extend(path.to_str().map(str::to_string));
        return 0;
    }
    let mut kept = 0;
    // Listing a folder that was never opened would ask the server for its content first
    if !(info.is_placeholder() && info.partial_on_disk()) {
        for entry in fs::read_dir(path).into_iter().flatten().flatten() {
            kept += remove_synced(&entry.path(), removed);
        }
    }
    // Fails when the folder is not empty
    if kept == 0 && fs::remove_dir(path).is_ok() {
        removed.extend(path.to_str().map(str::to_string));
    }
    kept
}

impl Mount {
    /// Returns the previous folders, for [`Self::apply_excluded_folders`].
    pub async fn set_excluded_folders(&self, folders: Vec<String>) -> Vec<String> {
        let mut config = self.config.write().await;
        let before = std::mem::replace(&mut config.excluded_folders, normalize(folders));
        self.ignore_matcher.write().await.set_excluded(&config.excluded_folders);
        before
    }

    pub async fn apply_excluded_folders(&self, before: Vec<String>) -> Result<()> {
        self.remove_excluded_folders(true).await?;
        let root = self.get_sync_path().await;
        for folder in before {
            let path = to_path(&root, &folder);
            if self.ignore_matcher.read().await.is_excluded(&path) {
                continue;
            }
            if path.exists() {
                self.command_tx.send(MountCommand::Sync {
                    local_paths: vec![path],
                    mode: SyncMode::FullHierarchy,
                    user_initiated: false,
                })?;
            } else if let Some(parent) = path.parent() {
                self.sync_last_presented_parent(root.clone(), parent.to_path_buf(), vec![path.clone()])
                    .await?;
            }
        }
        Ok(())
    }

    /// Deletes the local copies of excluded folders. Files that are not in the cloud stay.
    pub(crate) async fn remove_excluded_folders(&self, notify: bool) -> Result<()> {
        let folders: Vec<PathBuf> = {
            let config = self.config.read().await;
            config
                .excluded_folders
                .iter()
                .map(|folder| to_path(&config.sync_path, folder))
                .filter(|path| path.exists())
                .collect()
        };
        if folders.is_empty() {
            return Ok(());
        }

        // A running sync could still create files in there
        let _sync_guard = self.sync_lock.lock().await;
        let mut kept = 0;
        for folder in folders {
            self.task_queue.cancel_by_path(&folder).await?;
            self.removed_here.lock().unwrap().insert(folder.clone(), None);
            let path = folder.clone();
            let (removed, left) = tokio::task::spawn_blocking(move || {
                let mut removed = Vec::new();
                let left = remove_synced(&path, &mut removed);
                (removed, left)
            })
            .await?;
            self.removed_here.lock().unwrap().insert(folder.clone(), Some(Instant::now()));
            tracing::info!(target: "drive::excluded", id = %self.id, path = %folder.display(), removed = removed.len(), left, "Removed the local copy of an excluded folder");
            self.inventory.batch_delete_by_path(removed.iter().map(String::as_str).collect())?;
            kept += left;
        }
        if notify && kept > 0 {
            toast::send_general_text_toast(
                &t!("excludedFilesKeptTitle"),
                &t!("excludedFilesKeptMessage", "count" => kept),
            );
        }
        Ok(())
    }

    /// Whether this app deleted `path` itself, and not the user. The report of a deletion arrives a
    /// few seconds later, when the folder may already be synced again.
    pub(crate) fn was_removed_here(&self, path: &Path) -> bool {
        let mut removed = self.removed_here.lock().unwrap();
        removed.retain(|_, done| done.is_none_or(|done| done.elapsed() < Duration::from_secs(60)));
        path.ancestors().any(|part| removed.contains_key(part))
    }

    /// Keeps an excluded folder excluded when it, or a folder above it, gets another name.
    /// Both paths are relative to the sync root and use `/`.
    pub(crate) async fn follow_renamed_folder(&self, from: &str, to: &str) {
        if from.is_empty() || to.is_empty() {
            return;
        }
        let mut config = self.config.write().await;
        let mut changed = false;
        for folder in &mut config.excluded_folders {
            if let Some(name) = renamed(folder, from, to) {
                changed |= name != *folder;
                *folder = name;
            }
        }
        if changed {
            self.ignore_matcher.write().await.set_excluded(&config.excluded_folders);
            let _ = self.manager_command_tx.send(ManagerCommand::PersistConfig);
        }
    }

    /// What to delete from the cloud when `path` is deleted here: never an excluded folder, which
    /// the user does not see on this device.
    pub(crate) async fn without_excluded(&self, path: &Path) -> Result<Vec<PathBuf>> {
        let matcher = self.ignore_matcher.read().await;
        if !matcher.holds_excluded(path) {
            return Ok(vec![path.to_path_buf()]);
        }
        let mut whole: HashSet<PathBuf> = HashSet::new();
        for below in self.inventory.paths_below(&path.to_string_lossy())? {
            let below = PathBuf::from(below);
            if !matcher.holds_excluded(&below)
                && !matcher.is_excluded(&below)
                && !below.ancestors().any(|parent| whole.contains(parent))
            {
                whole.insert(below);
            }
        }
        Ok(whole.into_iter().collect())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_folder_names() {
        let folders = ["/A/B/", "a", "A\\C", "", "Ab", "D/E"].map(str::to_string).to_vec();
        assert_eq!(normalize(folders), ["a", "Ab", "D/E"]);
        assert_eq!(renamed("A/B", "a", "X/Y").unwrap(), "X/Y/B");
        assert_eq!(renamed("A/B", "A/B", "C").unwrap(), "C");
        assert_eq!(renamed("AB", "A", "C"), None);
        assert_eq!(renamed("A", "A/B", "C"), None);
        assert_eq!(renamed("é", "e", "C"), None);
    }

    #[test]
    fn test_files_that_are_not_in_the_cloud_stay() {
        let dir = tempfile::tempdir().unwrap();
        fs::create_dir_all(dir.path().join("a/empty")).unwrap();
        fs::write(dir.path().join("a/new.txt"), "only here").unwrap();
        let mut removed = Vec::new();
        assert_eq!(remove_synced(&dir.path().join("a"), &mut removed), 1);
        assert_eq!(fs::read(dir.path().join("a/new.txt")).unwrap(), b"only here");
        assert_eq!(removed, [dir.path().join("a").join("empty").to_str().unwrap()]);
    }
}
