//! Quiescent snapshot of a local file for upload.
//!
//! A sync engine reads a file in the background while other applications keep
//! using it. Reading such a file with a plain File::open gives no guarantee: the
//! size is sampled first and the bytes are streamed later, so a writer that
//! appends in between produces a remote copy that never existed as a coherent
//! local state (issue #64).
//!
//! Windows offers two properties that together solve this, and both are taken
//! from a single CreateFileW call:
//!
//! * Writer detection. The sharing check is symmetric: a share mode without
//!   FILE_SHARE_WRITE conflicts with any handle that already holds write
//!   access, so the open fails with ERROR_SHARING_VIOLATION while another
//!   process is writing. Readers are not disturbed, which matters because
//!   anti-virus scanners and thumbnail handlers open files continuously.
//! * Stable content. Once the handle exists no other process can obtain write
//!   access, so every byte read through it belongs to one point in time.
//!
//! FILE_SHARE_DELETE is granted so that applications which save by writing a
//! temporary file and renaming it over the original keep working. A rename
//! leaves this handle pointing at the replaced file image, so the read stays
//! coherent, but the path then refers to a different file: callers must use
//! FileSnapshot::matches_path to detect that and discard the upload.
//!
//! This mirrors the background-provider model Microsoft documents for
//! CfOpenFileWithOplock: participate in the file instead of blocking it. The
//! oplock variant is deliberately not used here because CF_OPEN_FILE_FLAG_EXCLUSIVE
//! is granted share-none, so an ordinary reader breaks the oplock and aborts the
//! upload; a share-read handle leaves readers untouched.

use std::{
    fs::File,
    io,
    os::windows::io::{FromRawHandle, RawHandle},
    path::{Path, PathBuf},
    time::SystemTime,
};

use anyhow::{Context, Result};
use tokio::task;
use windows::Win32::{
    Foundation::{CloseHandle, ERROR_ACCESS_DENIED, ERROR_SHARING_VIOLATION, FILETIME},
    Storage::FileSystem::{
        BY_HANDLE_FILE_INFORMATION, CreateFileW, FILE_ATTRIBUTE_NORMAL, FILE_FLAGS_AND_ATTRIBUTES,
        FILE_GENERIC_READ, FILE_SHARE_DELETE, FILE_SHARE_READ, GetFileInformationByHandle,
        OPEN_EXISTING,
    },
};
use windows::core::PCWSTR;
use widestring::U16CString;

/// Identity and size of a file at one point in time.
///
/// Two snapshots of the same path describe the same file only when the volume,
/// the file index and the size all match; a rename-based save replaces the file
/// and therefore changes the file index even when the size happens to be equal.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FileIdentity {
    volume_serial: u32,
    file_index: u64,
    size: u64,
}

impl FileIdentity {
    fn from_info(info: &BY_HANDLE_FILE_INFORMATION) -> Self {
        Self {
            volume_serial: info.dwVolumeSerialNumber,
            file_index: ((info.nFileIndexHigh as u64) << 32) | info.nFileIndexLow as u64,
            size: ((info.nFileSizeHigh as u64) << 32) | info.nFileSizeLow as u64,
        }
    }

    pub fn size(&self) -> u64 {
        self.size
    }

    fn same_file_as(&self, other: &Self) -> bool {
        self.volume_serial == other.volume_serial
            && self.file_index == other.file_index
            && self.size == other.size
    }
}

/// Why a snapshot could not be taken.
#[derive(Debug)]
pub enum SnapshotOpenError {
    /// Another process holds a write handle; the file is not at rest.
    InUse,
    /// Any other failure while opening the file.
    Other(anyhow::Error),
}

impl SnapshotOpenError {
    pub fn is_in_use(&self) -> bool {
        matches!(self, Self::InUse)
    }
}

impl std::fmt::Display for SnapshotOpenError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::InUse => write!(f, "file is in use by another application"),
            Self::Other(error) => write!(f, "{error:#}"),
        }
    }
}

impl std::error::Error for SnapshotOpenError {}

/// An open, quiescent view of a local file.
///
/// Holding this value denies write access to every other process, so drop it as
/// soon as the read is finished.
#[derive(Debug)]
pub struct FileSnapshot {
    file: File,
    identity: FileIdentity,
    last_write: Option<SystemTime>,
    path: PathBuf,
}

impl FileSnapshot {
    /// Open a path for reading and confirm no other process can write to it.
    pub async fn open(path: &Path) -> Result<Self, SnapshotOpenError> {
        let path = path.to_path_buf();
        let open_path = path.clone();
        let opened = task::spawn_blocking(move || open_sync(&open_path))
            .await
            .map_err(|error| SnapshotOpenError::Other(anyhow::Error::from(error)))?;

        let (file, identity, last_write) = opened?;
        Ok(Self {
            file,
            identity,
            last_write,
            path,
        })
    }

    /// Size the snapshot was taken at. This is the only size an upload may use.
    pub fn size(&self) -> u64 {
        self.identity.size()
    }

    pub fn last_write(&self) -> Option<SystemTime> {
        self.last_write
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn try_clone(&self) -> io::Result<File> {
        self.file.try_clone()
    }

    /// Whether the path still refers to the file this snapshot was taken from,
    /// with the same size.
    ///
    /// A rename-based save replaces the file, so the bytes just uploaded no
    /// longer describe the file on disk. In that case the entry must not be
    /// marked in sync; the replacement has content of its own to upload.
    pub fn matches_path(&self) -> Result<bool> {
        let current = match read_identity(&self.path) {
            Ok(info) => FileIdentity::from_info(&info),
            // The file was deleted or replaced between the read and this check.
            Err(error) if is_missing(&error) => return Ok(false),
            Err(error) => {
                return Err(error).context("failed to re-read file identity after upload");
            }
        };

        Ok(self.identity.same_file_as(&current))
    }
}

/// Identity of the file currently at a path, read without taking a read handle
/// on its content and without disturbing other openers.
pub fn path_identity(path: &Path) -> Result<FileIdentity> {
    Ok(FileIdentity::from_info(&read_identity(path)?))
}

fn open_sync(path: &Path) -> Result<(File, FileIdentity, Option<SystemTime>), SnapshotOpenError> {
    let wide = U16CString::from_os_str(path.as_os_str()).map_err(|error| {
        SnapshotOpenError::Other(anyhow::anyhow!(
            "path cannot be converted to a wide string: {error}"
        ))
    })?;

    // Read access plus no write sharing: this both rejects a file that a writer
    // currently holds and prevents a writer from appearing afterwards.
    let handle = unsafe {
        CreateFileW(
            PCWSTR(wide.as_ptr()),
            FILE_GENERIC_READ.0,
            FILE_SHARE_READ | FILE_SHARE_DELETE,
            None,
            OPEN_EXISTING,
            FILE_FLAGS_AND_ATTRIBUTES(FILE_ATTRIBUTE_NORMAL.0),
            None,
        )
    };

    let handle = match handle {
        Ok(handle) => handle,
        Err(error) => {
            // A writer already holds the file, or the volume rejects the rename
            // sharing we need to tolerate: either way the file is not at rest.
            if is_in_use_code(&error) {
                return Err(SnapshotOpenError::InUse);
            }
            return Err(SnapshotOpenError::Other(anyhow::anyhow!(
                "failed to open for a snapshot: {error}"
            )));
        }
    };

    let mut info = BY_HANDLE_FILE_INFORMATION::default();
    if let Err(error) = unsafe { GetFileInformationByHandle(handle, &mut info) } {
        unsafe { _ = CloseHandle(handle) };
        return Err(SnapshotOpenError::Other(anyhow::anyhow!(
            "failed to read file information: {error}"
        )));
    }

    // The handle must be owned by a File from here on so that every early
    // return closes it.
    let file = unsafe { File::from_raw_handle(handle.0 as RawHandle) };
    let identity = FileIdentity::from_info(&info);
    let last_write = filetime_to_system_time(info.ftLastWriteTime);

    Ok((file, identity, last_write))
}

fn read_identity(path: &Path) -> io::Result<BY_HANDLE_FILE_INFORMATION> {
    let wide = U16CString::from_os_str(path.as_os_str())
        .map_err(|error| io::Error::new(io::ErrorKind::InvalidInput, error.to_string()))?;

    // Desired access 0 (query attributes only) never disturbs another opener,
    // so this succeeds even while a writer holds the file. The share mode still
    // has to name what other handles hold, hence read plus delete.
    let handle = unsafe {
        CreateFileW(
            PCWSTR(wide.as_ptr()),
            0,
            FILE_SHARE_READ | FILE_SHARE_DELETE,
            None,
            OPEN_EXISTING,
            FILE_FLAGS_AND_ATTRIBUTES(FILE_ATTRIBUTE_NORMAL.0),
            None,
        )
    }
    .map_err(|error| io::Error::new(io::ErrorKind::Other, error.to_string()))?;

    let mut info = BY_HANDLE_FILE_INFORMATION::default();
    let result = unsafe { GetFileInformationByHandle(handle, &mut info) };
    unsafe { _ = CloseHandle(handle) };
    result.map_err(|error| io::Error::new(io::ErrorKind::Other, error.to_string()))?;

    Ok(info)
}

/// Whether a Win32 failure reported by CreateFileW means the file is busy.
///
/// The windows crate surfaces Win32 error codes wrapped as HRESULTs, so only
/// the low word carries the code.
fn is_in_use_code(error: &windows::core::Error) -> bool {
    let code = (error.code().0 as u32) & 0xFFFF;
    code == ERROR_SHARING_VIOLATION.0 || code == ERROR_ACCESS_DENIED.0
}

fn is_missing(error: &io::Error) -> bool {
    matches!(
        error.kind(),
        io::ErrorKind::NotFound | io::ErrorKind::PermissionDenied
    )
}

fn filetime_to_system_time(filetime: FILETIME) -> Option<SystemTime> {
    const TICKS_PER_SECOND: u64 = 10_000_000;
    const SECONDS_BETWEEN_EPOCHS: u64 = 11_644_473_600;

    if filetime.dwLowDateTime == 0 && filetime.dwHighDateTime == 0 {
        return None;
    }

    let ticks = ((filetime.dwHighDateTime as u64) << 32) | filetime.dwLowDateTime as u64;
    if ticks < SECONDS_BETWEEN_EPOCHS * TICKS_PER_SECOND {
        return None;
    }

    let secs_since_windows_epoch = ticks / TICKS_PER_SECOND;
    let subsecs_ticks = ticks % TICKS_PER_SECOND;
    let secs_since_unix_epoch = secs_since_windows_epoch - SECONDS_BETWEEN_EPOCHS;
    let nanos = subsecs_ticks * 100;

    Some(SystemTime::UNIX_EPOCH + std::time::Duration::new(secs_since_unix_epoch, nanos as u32))
}

#[cfg(test)]
mod tests {
    use super::FileSnapshot;
    use std::io::Write;

    /// Scratch directory under the workspace target directory.
    ///
    /// std::env::temp_dir() is not usable here: when TEMP is not set it falls
    /// back to the Windows directory, which this process may not write to.
    fn scratch_dir() -> std::path::PathBuf {
        let workspace = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .ancestors()
            .nth(2)
            .expect("crate lives two levels below the workspace root");
        let dir = workspace.join("target").join("snapshot-tests");
        std::fs::create_dir_all(&dir).expect("create scratch dir");
        dir
    }

    fn temp_file(name: &str) -> std::path::PathBuf {
        let path = scratch_dir().join(format!(
            "cloudreve-snapshot-{}-{}.tmp",
            name,
            std::process::id()
        ));
        let mut file = std::fs::File::create(&path).expect("create temp file");
        file.write_all(b"hello world").expect("write temp file");
        path
    }

    fn runtime() -> tokio::runtime::Runtime {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("runtime")
    }

    #[test]
    fn snapshot_reports_the_size_it_opened_at() {
        let path = temp_file("size");
        let snapshot = runtime().block_on(FileSnapshot::open(&path)).expect("snapshot");
        assert_eq!(snapshot.size(), 11);
        drop(snapshot);
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn snapshot_rejects_a_file_that_holds_write_access() {
        let path = temp_file("writer");
        // Stand in for an application editing the file: write access with no
        // write sharing, exactly the state the guard has to refuse.
        let writer = std::fs::OpenOptions::new()
            .write(true)
            .open(&path)
            .expect("open for writing");

        let error = runtime()
            .block_on(FileSnapshot::open(&path))
            .expect_err("a file held for writing must not be snapshotted");
        assert!(error.is_in_use(), "expected an in-use error, got {error}");

        drop(writer);
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn snapshot_allows_a_concurrent_reader() {
        let path = temp_file("reader");
        // Readers must not be disturbed; anti-virus and thumbnail handlers open
        // files constantly and would otherwise abort every upload.
        let reader = std::fs::File::open(&path).expect("open for reading");

        let snapshot = runtime()
            .block_on(FileSnapshot::open(&path))
            .expect("a reader must not block the snapshot");
        assert_eq!(snapshot.size(), 11);

        drop(reader);
        drop(snapshot);
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn snapshot_detects_a_file_replaced_under_the_same_name() {
        let path = temp_file("replace");
        let snapshot = runtime().block_on(FileSnapshot::open(&path)).expect("snapshot");
        assert!(snapshot.matches_path().expect("identity check"));

        // Replace the file the way an application that saves by renaming does.
        let replacement = path.with_extension("replacement");
        {
            let mut file = std::fs::File::create(&replacement).expect("create replacement");
            file.write_all(b"a completely different payload")
                .expect("write replacement");
        }
        std::fs::rename(&replacement, &path).expect("rename replacement over original");

        assert!(
            !snapshot.matches_path().expect("identity check"),
            "a replaced file must not match the snapshot"
        );

        drop(snapshot);
        let _ = std::fs::remove_file(&path);
        let _ = std::fs::remove_file(&replacement);
    }

    #[test]
    fn snapshot_detects_a_changed_size() {
        let path = temp_file("grow");
        let snapshot = runtime().block_on(FileSnapshot::open(&path)).expect("snapshot");
        assert!(snapshot.matches_path().expect("identity check"));
        drop(snapshot);

        let mut file = std::fs::OpenOptions::new()
            .append(true)
            .open(&path)
            .expect("reopen for appending");
        file.write_all(b"more").expect("append");
        drop(file);

        let second = runtime().block_on(FileSnapshot::open(&path)).expect("second snapshot");
        assert_eq!(second.size(), 15);

        drop(second);
        let _ = std::fs::remove_file(&path);
    }
}
