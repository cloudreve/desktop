//! Windows refuses to eject a disk while any program has something open on it. This asks the app to
//! let go of a sync folder when someone ejects its disk, and notices when it was just pulled out.

use anyhow::{Result, ensure};
use std::{
    ffi::c_void,
    fs::{File, OpenOptions},
    os::windows::{fs::OpenOptionsExt, io::AsRawHandle},
    path::Path,
    sync::Mutex,
};
use windows::Win32::{
    Devices::DeviceAndDriverInstallation::{
        CM_NOTIFY_ACTION, CM_NOTIFY_ACTION_DEVICEQUERYREMOVE, CM_NOTIFY_EVENT_DATA,
        CM_NOTIFY_FILTER, CM_NOTIFY_FILTER_TYPE_DEVICEHANDLE, CM_Register_Notification,
        CM_Unregister_Notification, CR_SUCCESS, HCMNOTIFICATION,
    },
    Foundation::{ERROR_SUCCESS, HANDLE},
    Storage::FileSystem::{FILE_FLAG_BACKUP_SEMANTICS, FILE_READ_ATTRIBUTES},
};

struct State {
    folder: Mutex<Option<File>>,
    let_go: Box<dyn Fn() + Send + Sync>,
}

pub struct EjectWatch {
    notification: HCMNOTIFICATION,
    state: *mut State,
}

// SAFETY: the handle can be used from any thread, and `State` is `Send + Sync`
unsafe impl Send for EjectWatch {}
unsafe impl Sync for EjectWatch {}

impl EjectWatch {
    /// `let_go` must not return before everything on the disk of `folder` is closed. Never drop the
    /// watch from inside it, because dropping waits for it.
    pub fn new(folder: &Path, let_go: impl Fn() + Send + Sync + 'static) -> Result<Self> {
        let file = OpenOptions::new()
            .access_mode(FILE_READ_ATTRIBUTES.0)
            .custom_flags(FILE_FLAG_BACKUP_SEMANTICS.0)
            .open(folder)?;
        let mut filter = CM_NOTIFY_FILTER {
            cbSize: size_of::<CM_NOTIFY_FILTER>() as u32,
            FilterType: CM_NOTIFY_FILTER_TYPE_DEVICEHANDLE,
            ..Default::default()
        };
        filter.u.DeviceHandle.hTarget = HANDLE(file.as_raw_handle());
        let state = Box::into_raw(Box::new(State {
            folder: Mutex::new(Some(file)),
            let_go: Box::new(let_go),
        }));
        let mut watch = Self { notification: HCMNOTIFICATION::default(), state };
        let result = unsafe {
            CM_Register_Notification(&filter, Some(state as *const c_void), Some(notified), &mut watch.notification)
        };
        ensure!(result == CR_SUCCESS, "CM_Register_Notification failed: {}", result.0);
        Ok(watch)
    }

    /// Whether the disk was pulled out, even if it is plugged in again by now: what was opened on it
    /// before stays unusable.
    pub fn disk_was_pulled(&self) -> bool {
        let folder = unsafe { &*self.state }.folder.lock().unwrap();
        folder.as_ref().is_some_and(|folder| folder.metadata().is_err())
    }
}

impl Drop for EjectWatch {
    fn drop(&mut self) {
        unsafe {
            if !self.notification.is_invalid() {
                let _ = CM_Unregister_Notification(self.notification);
            }
            drop(Box::from_raw(self.state));
        }
    }
}

unsafe extern "system" fn notified(
    _notification: HCMNOTIFICATION,
    state: *const c_void,
    action: CM_NOTIFY_ACTION,
    _data: *const CM_NOTIFY_EVENT_DATA,
    _size: u32,
) -> u32 {
    if action == CM_NOTIFY_ACTION_DEVICEQUERYREMOVE {
        let state = unsafe { &*(state as *const State) };
        (state.let_go)();
        state.folder.lock().unwrap().take();
    }
    ERROR_SUCCESS.0
}
