//! Gitignore-style pattern matching for sync ignore rules.
//!
//! This module provides an `IgnoreMatcher` that can match file paths against
//! gitignore-style patterns. Patterns are relative to the sync root path,
//! and input paths are expected to be absolute paths.
//!
//! On top of the drive's own patterns, any folder can hold a `.ignore` or `.cloudreveignore` file
//! with gitignore rules for that folder and everything below it. A blank file, or one that only says
//! `*`, ignores the folder itself.

#[cfg(windows)]
use crate::cfapi::placeholder::LocalFileInfo;
use ::ignore::gitignore::{Gitignore, GitignoreBuilder};
use anyhow::{Context, Result};
use globset::{Glob, GlobSet, GlobSetBuilder};
use std::{
    collections::{HashMap, HashSet},
    fs,
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

/// Read in this order, so `.cloudreveignore` wins over `.ignore` in the same folder.
const IGNORE_FILES: [&str; 2] = [".ignore", ".cloudreveignore"];

/// How long a folder's rules are trusted before its ignore files are read again. Keep it below the
/// FS watcher's 2s debounce, so an edited file is re-read before its event is handled.
const RULES_TTL: Duration = Duration::from_secs(1);

pub fn is_ignore_file(path: &Path) -> bool {
    path.file_name()
        .is_some_and(|name| IGNORE_FILES.iter().any(|file| name.eq_ignore_ascii_case(file)))
}

#[cfg(not(windows))]
struct LocalFileInfo {
    exists: bool,
    is_directory: bool,
    file_size: Option<u64>,
    partial: bool,
}

#[cfg(not(windows))]
impl LocalFileInfo {
    fn from_path(path: &Path) -> std::io::Result<Self> {
        let metadata = match fs::symlink_metadata(path) {
            Ok(metadata) => Some(metadata),
            Err(e) if matches!(e.kind(), std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory) => None,
            Err(e) => return Err(e),
        };
        #[cfg(target_os = "macos")]
        let partial = metadata.as_ref().is_some_and(|metadata| {
            const SF_DATALESS: u32 = 0x4000_0000;
            std::os::macos::fs::MetadataExt::st_flags(metadata) & SF_DATALESS != 0
        });
        #[cfg(not(target_os = "macos"))]
        let partial = false;
        Ok(Self {
            exists: metadata.is_some(),
            is_directory: metadata.as_ref().is_some_and(|metadata| metadata.is_dir()),
            file_size: metadata.as_ref().map(|metadata| metadata.len()),
            partial,
        })
    }

    fn partial_on_disk(&self) -> bool {
        self.partial
    }
}

/// An ignore file in `dir` that is not in the cloud yet, or was edited since.
#[cfg(windows)]
pub fn unsynced_ignore_file(dir: &Path) -> Option<PathBuf> {
    IGNORE_FILES.iter().map(|name| dir.join(name)).find(|file| {
        LocalFileInfo::from_path(file).is_ok_and(|info| info.exists && !info.in_sync())
    })
}

#[derive(Debug)]
struct FolderRules {
    checked: Instant,
    stale: bool,
    on_disk: bool,
    text: String,
    rules: Option<Arc<Gitignore>>,
}

impl FolderRules {
    /// `read_rules` ends every file it finds with a line break, so a blank file is not empty here.
    fn ignores_folder(&self) -> bool {
        !self.text.is_empty() && matches!(self.text.trim(), "" | "*")
    }
}

#[derive(Debug, Default)]
struct RuleCache {
    folders: HashMap<PathBuf, FolderRules>,
    changed: HashSet<PathBuf>,
}

impl RuleCache {
    fn reload(&mut self, dir: &Path) {
        // Looking inside a folder that is not listed yet would make the system call back into us.
        let on_disk = LocalFileInfo::from_path(dir)
            .is_ok_and(|info| info.exists && !info.partial_on_disk());
        let text = if on_disk {
            read_rules(dir)
        } else {
            Some(String::new())
        };
        let (text, rules) = match (text, self.folders.remove(dir)) {
            // Keep the last known rules, or ignored files would be uploaded in the meantime.
            (None, Some(old)) => (old.text, old.rules),
            (None, None) => (String::new(), None),
            (Some(text), Some(old)) if text == old.text => (text, old.rules),
            (Some(text), old) => {
                // Seeing a folder's rules for the first time is not an edit.
                if old.is_some() {
                    self.changed.insert(dir.to_path_buf());
                }
                let rules = parse_rules(dir, &text);
                (text, rules)
            }
        };
        self.folders.insert(
            dir.to_path_buf(),
            FolderRules {
                checked: Instant::now(),
                stale: false,
                on_disk,
                text,
                rules,
            },
        );
    }
}

/// Returns `None` when an ignore file exists but is locked or not downloaded yet.
fn read_rules(dir: &Path) -> Option<String> {
    let mut text = String::new();
    for name in IGNORE_FILES {
        let file = dir.join(name);
        let info = LocalFileInfo::from_path(&file).ok()?;
        if !info.exists || info.is_directory {
            continue;
        }
        // Reading it now would block on its download.
        let blank = info.file_size == Some(0);
        if info.partial_on_disk() && !blank {
            return None;
        }
        let bytes = if blank { Vec::new() } else { fs::read(&file).ok()? };
        text.push_str(String::from_utf8_lossy(&bytes).trim_start_matches('\u{feff}'));
        text.push('\n');
    }
    Some(text)
}

fn parse_rules(dir: &Path, text: &str) -> Option<Arc<Gitignore>> {
    if text.trim().is_empty() {
        return None;
    }
    let mut builder = GitignoreBuilder::new(dir);
    let _ = builder.case_insensitive(true);
    for line in text.lines() {
        if let Err(e) = builder.add_line(None, line) {
            tracing::warn!(target: "drive::ignore", folder = %dir.display(), line, error = %e, "Skipping invalid ignore rule");
        }
    }
    match builder.build() {
        Ok(rules) => Some(Arc::new(rules)),
        Err(e) => {
            tracing::warn!(target: "drive::ignore", folder = %dir.display(), error = %e, "Failed to build ignore rules");
            None
        }
    }
}

/// A wrapper around `GlobSet` for matching ignore patterns (gitignore-style).
///
/// The matcher stores the sync root path and automatically strips it from
/// absolute paths before matching against the patterns.
#[derive(Debug)]
pub struct IgnoreMatcher {
    globset: GlobSet,
    /// Original patterns for debugging/logging
    patterns: Vec<String>,
    /// The sync root path - patterns are relative to this path
    sync_root: PathBuf,
    /// Rules from the ignore files found in synced folders
    cache: Mutex<RuleCache>,
    /// Folders that are only kept in the cloud, see [`Self::set_excluded`]
    excluded: Vec<String>,
}

fn folder_key(relative: &Path) -> String {
    relative.to_string_lossy().replace('\\', "/").to_lowercase()
}

impl IgnoreMatcher {
    /// Build an IgnoreMatcher from a list of gitignore-style patterns.
    ///
    /// # Arguments
    /// * `patterns` - List of gitignore-style patterns
    /// * `sync_root` - The sync root path. All patterns are relative to this path,
    ///                 and input paths will have this prefix stripped before matching.
    ///
    /// # Pattern Syntax
    /// - `*.log` - Matches any file ending with `.log` anywhere in the tree
    /// - `temp/` - Matches any directory named `temp` anywhere
    /// - `/build` - Matches `build` only at the sync root level
    /// - `docs/*.md` - Matches `.md` files in any `docs` directory
    /// - `#comment` - Lines starting with `#` are treated as comments
    pub fn new(patterns: &[String], sync_root: PathBuf) -> Result<Self> {
        let mut builder = GlobSetBuilder::new();

        for pattern in patterns {
            let pattern = pattern.trim();
            if pattern.is_empty() || pattern.starts_with('#') {
                // Skip empty lines and comments (gitignore-style)
                continue;
            }

            // Handle gitignore-style patterns:
            // - Patterns without '/' match anywhere in the path
            // - Patterns starting with '/' are anchored to root
            // - Patterns ending with '/' match directories only (we treat as prefix match)
            let glob_pattern = if pattern.contains('/') || pattern.contains('\\') {
                // Normalize path separators to forward slashes for glob matching
                let normalized = pattern.replace('\\', "/");

                // Pattern contains path separator
                if normalized.starts_with('/') {
                    // Anchored pattern - remove leading '/' and match from start
                    normalized[1..].to_string()
                } else {
                    // Match anywhere in the path
                    format!("**/{}", normalized)
                }
            } else {
                // Simple filename pattern - match anywhere
                format!("**/{}", pattern)
            };

            let glob = Glob::new(&glob_pattern)
                .with_context(|| format!("Invalid ignore pattern: {}", pattern))?;
            builder.add(glob);
        }

        // Add default set for office temp files
        builder.add(Glob::new("**/~*")?);
        builder.add(Glob::new("**/.~lock.*")?);
        builder.add(Glob::new("**/~*.tmp")?);

        let globset = builder
            .build()
            .context("Failed to build ignore pattern matcher")?;

        Ok(Self {
            globset,
            patterns: patterns.to_vec(),
            sync_root,
            cache: Mutex::default(),
            excluded: Vec::new(),
        })
    }

    /// Folders, relative to the sync root, that stay in the cloud and not on this device. They match
    /// like the drive's own patterns, so ignore files never delete them from the cloud.
    pub fn set_excluded(&mut self, folders: &[String]) {
        self.excluded = folders.iter().map(|folder| folder_key(Path::new(folder))).collect();
    }

    /// Whether `path` is one of the excluded folders, or inside one.
    pub fn is_excluded(&self, path: &Path) -> bool {
        path.strip_prefix(&self.sync_root).is_ok_and(|relative| {
            relative.ancestors().any(|part| self.excluded.contains(&folder_key(part)))
        })
    }

    /// Whether there is an excluded folder somewhere below `path`.
    pub fn holds_excluded(&self, path: &Path) -> bool {
        path.strip_prefix(&self.sync_root).is_ok_and(|relative| {
            let prefix = folder_key(relative) + "/";
            self.excluded.iter().any(|folder| folder.starts_with(&prefix))
        })
    }

    /// Create an empty matcher that matches nothing.
    ///
    /// # Arguments
    /// * `sync_root` - The sync root path (still required for consistency)
    pub fn empty(sync_root: PathBuf) -> Self {
        Self {
            globset: GlobSet::empty(),
            patterns: Vec::new(),
            sync_root,
            cache: Mutex::default(),
            excluded: Vec::new(),
        }
    }

    /// Check if an absolute path, or any folder above it, is ignored.
    ///
    /// The path will have the sync root prefix stripped before matching.
    /// If the path is not under the sync root, it will not match any patterns.
    ///
    /// A path that is already gone counts as a folder, so that deleting an ignored folder never
    /// deletes a remote folder of the same name.
    ///
    /// # Arguments
    /// * `path` - The absolute path to check
    ///
    /// # Returns
    /// `true` if the path matches any ignore pattern, `false` otherwise
    pub fn is_match<P: AsRef<Path>>(&self, path: P) -> bool {
        let path = path.as_ref();
        let is_dir = LocalFileInfo::from_path(path)
            .map_or(true, |info| !info.exists || info.is_directory);
        self.is_match_as(path, is_dir)
    }

    /// Same as [`Self::is_match`], for callers that know the type of a path that may not exist yet.
    pub fn is_match_as(&self, path: &Path, is_dir: bool) -> bool {
        let Ok(relative_path) = path.strip_prefix(&self.sync_root) else {
            // Path is not under sync root, cannot match
            return false;
        };

        // Go down from the sync root: like git, nothing inside an ignored folder can be re-included.
        let mut current = self.sync_root.clone();
        let mut rules: Vec<Arc<Gitignore>> = Vec::new();
        let mut on_disk = self.collect_rules(&current, &mut rules).0;
        let mut components = relative_path.components().peekable();
        while let Some(component) = components.next() {
            current.push(component);
            if current
                .strip_prefix(&self.sync_root)
                .is_ok_and(|prefix| self.is_match_relative(prefix))
            {
                return true;
            }
            let is_dir = is_dir || components.peek().is_some();
            // The closest ignore file with a matching rule decides.
            if rules
                .iter()
                .rev()
                .map(|rules| rules.matched(&current, is_dir))
                .find(|result| !result.is_none())
                .is_some_and(|result| result.is_ignore())
            {
                return true;
            }
            if is_dir && on_disk {
                // Never asked for the sync root, where a blank file would empty the whole drive
                let (listed, ignores_folder) = self.collect_rules(&current, &mut rules);
                if ignores_folder {
                    return true;
                }
                on_disk = listed;
            }
        }
        false
    }

    /// Adds the rules of `dir`, if any. Returns whether anything below it is on disk, and whether
    /// an ignore file in it ignores the folder itself.
    fn collect_rules(&self, dir: &Path, rules: &mut Vec<Arc<Gitignore>>) -> (bool, bool) {
        let mut cache = self.cache.lock().unwrap();
        if cache
            .folders
            .get(dir)
            .is_none_or(|folder| folder.stale || folder.checked.elapsed() >= RULES_TTL)
        {
            cache.reload(dir);
        }
        let folder = &cache.folders[dir];
        rules.extend(folder.rules.clone());
        (folder.on_disk, folder.ignores_folder())
    }

    /// Whether `path` is ignored by an ignore file, and not by the drive's own patterns.
    pub fn is_match_by_file(&self, path: &Path, is_dir: bool) -> bool {
        let by_pattern = path
            .strip_prefix(&self.sync_root)
            .is_ok_and(|relative| relative.ancestors().any(|part| self.is_match_relative(part)));
        !by_pattern && self.is_match_as(path, is_dir)
    }

    /// Read the folder of this ignore file again, and report it in the next [`Self::take_changed`].
    pub fn mark_changed(&self, ignore_file: &Path) {
        if let Some(dir) = ignore_file.parent() {
            let mut cache = self.cache.lock().unwrap();
            if let Some(folder) = cache.folders.get_mut(dir) {
                folder.stale = true;
            }
            cache.changed.insert(dir.to_path_buf());
        }
    }

    /// Folders whose ignore files were added, edited or deleted since the last call. A folder that
    /// is gone is left out, because syncing it would restore it from the cloud.
    pub fn take_changed(&self) -> Vec<PathBuf> {
        let changed = std::mem::take(&mut self.cache.lock().unwrap().changed);
        changed.into_iter().filter(|dir| dir.is_dir()).collect()
    }

    /// Check if a path (given as relative path from sync root) matches any patterns.
    ///
    /// Use this when you already have a relative path.
    ///
    /// # Arguments
    /// * `relative_path` - Path relative to sync root
    ///
    /// # Returns
    /// `true` if the path matches any ignore pattern, `false` otherwise
    pub fn is_match_relative<P: AsRef<Path>>(&self, relative_path: P) -> bool {
        let normalized = relative_path.as_ref().to_string_lossy().replace('\\', "/");

        self.globset.is_match(&normalized) || self.excluded.contains(&normalized.to_lowercase())
    }

    /// Check if a filename (without path) matches any of the ignore patterns.
    ///
    /// This is useful for quick checks on just the filename.
    /// Note: This only matches patterns that don't contain path separators.
    ///
    /// # Arguments
    /// * `filename` - The filename to check (without path)
    ///
    /// # Returns
    /// `true` if the filename matches any ignore pattern, `false` otherwise
    pub fn is_match_filename(&self, filename: &str) -> bool {
        self.globset.is_match(filename)
    }

    /// Get the original patterns for debugging/logging.
    pub fn patterns(&self) -> &[String] {
        &self.patterns
    }

    /// Get the sync root path.
    pub fn sync_root(&self) -> &Path {
        &self.sync_root
    }

    /// Check if the matcher has any patterns.
    pub fn is_empty(&self) -> bool {
        self.globset.is_empty()
    }

    /// Get the number of patterns.
    pub fn len(&self) -> usize {
        self.globset.len()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(windows)]
    #[test]
    fn test_simple_pattern() {
        let sync_root = PathBuf::from("C:\\Users\\test\\sync");
        let patterns = vec!["*.log".to_string()];
        let matcher = IgnoreMatcher::new(&patterns, sync_root.clone()).unwrap();

        assert!(matcher.is_match("C:\\Users\\test\\sync\\debug.log"));
        assert!(matcher.is_match("C:\\Users\\test\\sync\\subdir\\error.log"));
        assert!(!matcher.is_match("C:\\Users\\test\\sync\\readme.txt"));
    }

    #[cfg(windows)]
    #[test]
    fn test_anchored_pattern() {
        let sync_root = PathBuf::from("C:\\Users\\test\\sync");
        let patterns = vec!["/build".to_string()];
        let matcher = IgnoreMatcher::new(&patterns, sync_root.clone()).unwrap();

        assert!(matcher.is_match("C:\\Users\\test\\sync\\build"));
        assert!(!matcher.is_match("C:\\Users\\test\\sync\\src\\build"));
    }

    #[cfg(windows)]
    #[test]
    fn test_directory_pattern() {
        let sync_root = PathBuf::from("C:\\Users\\test\\sync");
        let patterns = vec!["node_modules".to_string()];
        let matcher = IgnoreMatcher::new(&patterns, sync_root.clone()).unwrap();

        assert!(matcher.is_match("C:\\Users\\test\\sync\\node_modules"));
        assert!(matcher.is_match("C:\\Users\\test\\sync\\project\\node_modules"));
    }

    #[cfg(windows)]
    #[test]
    fn test_path_pattern() {
        let sync_root = PathBuf::from("C:\\Users\\test\\sync");
        let patterns = vec!["docs/*.md".to_string()];
        let matcher = IgnoreMatcher::new(&patterns, sync_root.clone()).unwrap();

        assert!(matcher.is_match("C:\\Users\\test\\sync\\docs\\readme.md"));
        assert!(matcher.is_match("C:\\Users\\test\\sync\\project\\docs\\api.md"));
        assert!(!matcher.is_match("C:\\Users\\test\\sync\\readme.md"));
    }

    #[cfg(windows)]
    #[test]
    fn test_comment_and_empty_lines() {
        let sync_root = PathBuf::from("C:\\Users\\test\\sync");
        let patterns = vec![
            "# This is a comment".to_string(),
            "".to_string(),
            "  ".to_string(),
            "*.tmp".to_string(),
        ];
        let matcher = IgnoreMatcher::new(&patterns, sync_root.clone()).unwrap();

        assert_eq!(matcher.len(), 4); // *.tmp and the three built-in office patterns
        assert!(matcher.is_match("C:\\Users\\test\\sync\\file.tmp"));
    }

    #[cfg(windows)]
    #[test]
    fn test_path_outside_sync_root() {
        let sync_root = PathBuf::from("C:\\Users\\test\\sync");
        let patterns = vec!["*.log".to_string()];
        let matcher = IgnoreMatcher::new(&patterns, sync_root.clone()).unwrap();

        // Path outside sync root should never match
        assert!(!matcher.is_match("C:\\Other\\path\\debug.log"));
    }

    #[cfg(windows)]
    #[test]
    fn test_relative_path_matching() {
        let sync_root = PathBuf::from("C:\\Users\\test\\sync");
        let patterns = vec!["*.log".to_string(), "/build".to_string()];
        let matcher = IgnoreMatcher::new(&patterns, sync_root).unwrap();

        assert!(matcher.is_match_relative("debug.log"));
        assert!(matcher.is_match_relative("subdir/error.log"));
        assert!(matcher.is_match_relative("build"));
        assert!(!matcher.is_match_relative("src/build"));
    }

    #[test]
    fn test_ignore_files_apply_to_their_folder_and_below() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        fs::create_dir_all(root.join("sub")).unwrap();
        fs::write(root.join("cache"), "a file, not a folder").unwrap();
        fs::write(
            root.join(".ignore"),
            "# comment\r\n*.log\r\nbuild/\r\ncache/\r\n/top.txt\r\n",
        )
        .unwrap();
        fs::write(
            root.join("sub").join(".cloudreveignore"),
            "!keep.log\nsecret.txt\n",
        )
        .unwrap();
        let matcher =
            IgnoreMatcher::new(&["node_modules".to_string()], root.to_path_buf()).unwrap();
        let ignored = |path: &str| matcher.is_match(root.join(path));

        assert!(ignored("a.log"));
        assert!(ignored("A.LOG"));
        assert!(ignored("keep.log"));
        assert!(ignored("sub/a.log"));
        assert!(!ignored("sub/keep.log"));
        assert!(ignored("sub/secret.txt"));
        assert!(!ignored("secret.txt"));
        assert!(ignored("top.txt"));
        assert!(!ignored("sub/top.txt"));
        // Folder-only rules: a missing path may have been the folder, an existing file is not.
        assert!(ignored("build"));
        assert!(ignored("build/out/app.exe"));
        assert!(!ignored("cache"));
        // The drive's own patterns cover what is inside a matching folder too.
        assert!(ignored("sub/node_modules/pkg/index.js"));
        assert!(!ignored(".ignore"));
    }

    #[test]
    fn test_edited_ignore_file_is_reloaded_and_reported() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        fs::write(root.join(".ignore"), "*.log").unwrap();
        let matcher = IgnoreMatcher::new(&[], root.to_path_buf()).unwrap();
        assert!(matcher.is_match(root.join("a.log")));
        assert!(matcher.take_changed().is_empty());

        fs::write(root.join(".ignore"), "*.bak").unwrap();
        std::thread::sleep(RULES_TTL);
        assert!(!matcher.is_match(root.join("a.log")));
        assert!(matcher.is_match(root.join("a.bak")));
        assert_eq!(matcher.take_changed(), [root.to_path_buf()]);
        assert!(matcher.take_changed().is_empty());

        fs::remove_file(root.join(".ignore")).unwrap();
        std::thread::sleep(RULES_TTL);
        assert!(!matcher.is_match(root.join("a.bak")));
        assert_eq!(matcher.take_changed(), [root.to_path_buf()]);

        matcher.mark_changed(&root.join("gone").join(".ignore"));
        assert!(matcher.take_changed().is_empty());
    }

    #[test]
    fn test_blank_ignore_file_ignores_its_folder_but_never_the_sync_root() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        for name in ["blank", "star", "comment", "mixed"] {
            fs::create_dir_all(root.join(name).join("sub")).unwrap();
        }
        fs::write(root.join(".ignore"), "").unwrap();
        fs::write(root.join("blank").join(".ignore"), " \r\n").unwrap();
        fs::write(root.join("star").join(".cloudreveignore"), "*\n").unwrap();
        fs::write(root.join("comment").join(".ignore"), "# *.log\n").unwrap();
        fs::write(root.join("mixed").join(".ignore"), "").unwrap();
        fs::write(root.join("mixed").join(".cloudreveignore"), "*.log\n").unwrap();
        let matcher = IgnoreMatcher::new(&[], root.to_path_buf()).unwrap();
        let ignored = |path: &str| matcher.is_match(root.join(path));

        assert!(!matcher.is_match(root));
        assert!(!ignored("a.txt"));
        for name in ["blank", "star"] {
            assert!(ignored(name));
            assert!(ignored(&format!("{name}/sub/a.txt")));
        }
        assert!(ignored("blank/.ignore"));
        assert!(!ignored("comment") && !ignored("comment/a.log"));
        assert!(!ignored("mixed") && !ignored("mixed/a.txt") && ignored("mixed/a.log"));
    }

    #[test]
    fn test_excluded_folders_never_leave_the_cloud() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        fs::write(root.join(".ignore"), "Photos/\nbuild/\n").unwrap();
        let mut matcher = IgnoreMatcher::new(&[], root.to_path_buf()).unwrap();
        matcher.set_excluded(&["photos".to_string(), "Work/Old [1]".to_string()]);
        let path = |parts: &[&str]| parts.iter().fold(root.to_path_buf(), |path, part| path.join(part));

        for excluded in [&["Photos"][..], &["Photos", "a.jpg"], &["Work", "old [1]", "b.txt"]] {
            assert!(matcher.is_match(path(excluded)) && matcher.is_excluded(&path(excluded)));
            // Only these are deleted from the cloud
            assert!(!matcher.is_match_by_file(&path(excluded), true));
        }
        for synced in [&["Photos2"][..], &["Work"], &["Work", "Old 1"], &["Other", "Photos2"]] {
            assert!(!matcher.is_match(path(synced)) && !matcher.is_excluded(&path(synced)));
        }
        assert!(matcher.is_match_by_file(&path(&["build"]), true));
        assert!(matcher.holds_excluded(&path(&["Work"])));
        assert!(!matcher.holds_excluded(&path(&["Photos"])) && !matcher.holds_excluded(&path(&["Wor"])));
        assert!(!matcher.is_match(root));
    }

    #[test]
    fn test_drive_patterns_do_not_count_as_ignore_file_matches() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        fs::write(root.join(".ignore"), "build/\nnode_modules/\n").unwrap();
        let matcher =
            IgnoreMatcher::new(&["node_modules".to_string()], root.to_path_buf()).unwrap();

        assert!(matcher.is_match_by_file(&root.join("build"), true));
        assert!(matcher.is_match_by_file(&root.join("build").join("a.txt"), false));
        assert!(!matcher.is_match_by_file(&root.join("src"), true));
        assert!(matcher.is_match_as(&root.join("node_modules"), true));
        assert!(!matcher.is_match_by_file(&root.join("node_modules"), true));
        assert!(!matcher.is_match_by_file(&root.join("node_modules").join("a.txt"), false));
    }
}
