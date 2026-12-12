//! Recursive enumeration of locally created directory subtrees.
//!
//! Windows reports a single notification for the directory itself when a
//! populated directory is moved or copied into a watched tree; the per-child
//! notifications are either never raised or collapsed by the debouncer. A
//! create handler that only schedules the directory would therefore create an
//! empty remote folder and silently drop everything inside it.
//!
//! [`collect_subtree`] walks such a directory once, so every descendant can be
//! scheduled for upload as if it had produced its own create notification.

use std::collections::VecDeque;
use std::fs;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};

use crate::drive::ignore::IgnoreMatcher;

/// `FILE_ATTRIBUTE_REPARSE_POINT`: set on symlinks, junctions and other
/// reparse points. Those are never followed, so a link pointing back up the
/// tree cannot turn the walk into an endless one.
const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x400;

/// Maximum number of directory levels walked below the created entry.
///
/// The walk is breadth first and iterative, so this is only a guard against
/// pathological trees, not a functional limit.
const MAX_DEPTH: usize = 64;

/// Outcome of [`collect_subtree`].
#[derive(Debug, Default)]
pub struct SubtreeScan {
    /// Descendant paths, every parent listed before its children.
    pub paths: Vec<PathBuf>,
    /// Entries skipped because they matched an ignore pattern.
    pub ignored: usize,
    /// Entries skipped because they are symbolic links or reparse points.
    pub links: usize,
    /// Entries skipped because the depth limit was reached.
    pub too_deep: usize,
}

impl SubtreeScan {
    pub fn is_empty(&self) -> bool {
        self.paths.is_empty()
    }
}

/// Collect every descendant of `root`, listing parents before their children.
///
/// Entries matching an ignore pattern are pruned together with their subtree,
/// matching how the sync engine treats ignored paths. Symbolic links and other
/// reparse points are skipped rather than followed.
///
/// A missing `root` (removed again before the debounced events are processed)
/// yields an empty scan instead of an error.
pub fn collect_subtree(root: &Path, matcher: Option<&IgnoreMatcher>) -> Result<SubtreeScan> {
    let mut scan = SubtreeScan::default();
    let mut queue: VecDeque<(PathBuf, usize)> = VecDeque::new();
    queue.push_back((root.to_path_buf(), 0));

    while let Some((directory, depth)) = queue.pop_front() {
        let entries = match fs::read_dir(&directory) {
            Ok(entries) => entries,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => continue,
            Err(err) => {
                return Err(err).context(format!(
                    "failed to enumerate directory {}",
                    directory.display()
                ));
            }
        };

        // Collect first so the traversal order does not depend on the order the
        // filesystem happens to return entries in.
        let mut children: Vec<PathBuf> = Vec::new();
        for entry in entries {
            let entry = match entry {
                Ok(entry) => entry,
                Err(err) => {
                    tracing::warn!(
                        target: "drive::subtree",
                        directory = %directory.display(),
                        error = %err,
                        "Failed to read directory entry, skipping"
                    );
                    continue;
                }
            };
            children.push(entry.path());
        }
        children.sort();

        for child in children {
            if matcher.is_some_and(|matcher| matcher.is_match(&child)) {
                tracing::trace!(
                    target: "drive::subtree",
                    path = %child.display(),
                    "Skipping ignored path during subtree scan"
                );
                scan.ignored += 1;
                continue;
            }

            let metadata = match fs::symlink_metadata(&child) {
                Ok(metadata) => metadata,
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => continue,
                Err(err) => {
                    tracing::warn!(
                        target: "drive::subtree",
                        path = %child.display(),
                        error = %err,
                        "Failed to read metadata, skipping"
                    );
                    continue;
                }
            };

            if is_reparse_point(&metadata) {
                tracing::debug!(
                    target: "drive::subtree",
                    path = %child.display(),
                    "Skipping symbolic link during subtree scan"
                );
                scan.links += 1;
                continue;
            }

            let is_directory = metadata.is_dir();
            scan.paths.push(child.clone());

            if is_directory {
                if depth + 1 >= MAX_DEPTH {
                    tracing::warn!(
                        target: "drive::subtree",
                        path = %child.display(),
                        limit = MAX_DEPTH,
                        "Subtree scan reached depth limit, not descending further"
                    );
                    scan.too_deep += 1;
                    continue;
                }
                queue.push_back((child, depth + 1));
            }
        }
    }

    Ok(scan)
}

#[cfg(windows)]
fn is_reparse_point(metadata: &fs::Metadata) -> bool {
    use std::os::windows::fs::MetadataExt;

    metadata.file_type().is_symlink()
        || metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0
}

#[cfg(not(windows))]
fn is_reparse_point(metadata: &fs::Metadata) -> bool {
    metadata.file_type().is_symlink()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashSet;

    /// Build a directory tree from relative paths; entries ending in `/` become
    /// directories, everything else becomes a file.
    fn build_tree(root: &Path, entries: &[&str]) {
        for entry in entries {
            let path = root.join(entry);
            if entry.ends_with('/') {
                fs::create_dir_all(&path).unwrap();
            } else {
                if let Some(parent) = path.parent() {
                    fs::create_dir_all(parent).unwrap();
                }
                fs::write(&path, b"x").unwrap();
            }
        }
    }

    fn relative(root: &Path, paths: &[PathBuf]) -> Vec<String> {
        let mut relative: Vec<String> = paths
            .iter()
            .map(|path| {
                path.strip_prefix(root)
                    .unwrap()
                    .to_string_lossy()
                    .replace('\\', "/")
            })
            .collect();
        relative.sort();
        relative
    }

    #[test]
    fn collects_nested_children_parents_first() {
        let temp = tempfile::tempdir().unwrap();
        let directory = temp.path().join("episode");
        build_tree(
            &directory,
            &["a.mp4", "notes/b.txt", "notes/deep/c.txt", "config.json"],
        );

        let scan = collect_subtree(&directory, None).unwrap();

        assert_eq!(
            relative(&directory, &scan.paths),
            vec![
                "a.mp4",
                "config.json",
                "notes",
                "notes/b.txt",
                "notes/deep",
                "notes/deep/c.txt",
            ]
        );
        assert_eq!(scan.ignored, 0);
        assert_eq!(scan.links, 0);
        assert_eq!(scan.too_deep, 0);

        // A parent has to be scheduled before the children it contains,
        // otherwise a child upload can run before its remote folder exists.
        let position = |name: &str| {
            scan.paths
                .iter()
                .position(|path| path.ends_with(name))
                .unwrap_or_else(|| panic!("{name} missing from scan"))
        };
        assert!(position("notes") < position("b.txt"));
        assert!(position("notes/deep") < position("c.txt"));
    }

    #[test]
    fn missing_root_yields_empty_scan() {
        let temp = tempfile::tempdir().unwrap();
        let scan = collect_subtree(&temp.path().join("gone"), None).unwrap();
        assert!(scan.is_empty());
    }

    #[test]
    fn empty_directory_yields_empty_scan() {
        let temp = tempfile::tempdir().unwrap();
        let directory = temp.path().join("empty");
        fs::create_dir_all(&directory).unwrap();

        let scan = collect_subtree(&directory, None).unwrap();
        assert!(scan.is_empty());
    }

    #[test]
    fn ignored_entries_are_pruned_with_their_subtree() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().to_path_buf();
        let directory = root.join("project");
        build_tree(
            &directory,
            &["main.rs", "debug.log", "node_modules/pkg/index.js"],
        );

        let matcher =
            IgnoreMatcher::new(&["*.log".to_string(), "node_modules".to_string()], root).unwrap();
        let scan = collect_subtree(&directory, Some(&matcher)).unwrap();

        assert_eq!(relative(&directory, &scan.paths), vec!["main.rs"]);
        // debug.log and node_modules; the ignored directory is pruned, so
        // node_modules/pkg/index.js is never visited.
        assert_eq!(scan.ignored, 2);
    }

    #[cfg(windows)]
    #[test]
    fn directory_symlink_is_not_followed() {
        use std::os::windows::fs::symlink_dir;

        let temp = tempfile::tempdir().unwrap();
        let target = temp.path().join("target");
        fs::create_dir_all(&target).unwrap();
        fs::write(target.join("inside.txt"), b"x").unwrap();

        let directory = temp.path().join("holder");
        fs::create_dir_all(&directory).unwrap();
        fs::write(directory.join("real.txt"), b"x").unwrap();
        if symlink_dir(&target, directory.join("link")).is_err() {
            // Creating a directory symlink needs Developer Mode or an elevated
            // token; there is nothing to assert when this host forbids it.
            return;
        }

        let scan = collect_subtree(&directory, None).unwrap();
        let names: HashSet<String> = relative(&directory, &scan.paths).into_iter().collect();
        assert!(names.contains("real.txt"));
        assert!(!names.iter().any(|name| name.starts_with("link")));
        assert_eq!(scan.links, 1);
    }
}
