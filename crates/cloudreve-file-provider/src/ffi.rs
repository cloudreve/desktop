use crate::{
    backend,
    model::{Operation, ProviderError},
    store::DomainStore,
};
use anyhow::Context;
use cloudreve_sync::uploader::{ProgressCallback, ProgressUpdate};
use serde::Deserialize;
use serde_json::{Value, json};
use std::{
    collections::HashMap,
    ffi::{CStr, CString, c_char},
    path::PathBuf,
    sync::{
        Arc, Mutex, OnceLock,
        atomic::{AtomicU64, Ordering},
    },
};
use tokio_util::sync::CancellationToken;

#[derive(Default)]
pub(crate) struct OperationControl {
    pub cancel: CancellationToken,
    pub completed: AtomicU64,
    pub total: AtomicU64,
    pub local_root: OnceLock<PathBuf>,
    activity: Mutex<Option<crate::activity::Activity>>,
}

impl ProgressCallback for OperationControl {
    fn on_progress(&self, update: ProgressUpdate) {
        self.total.store(update.total_size, Ordering::Relaxed);
        self.completed.store(update.uploaded, Ordering::Relaxed);
    }
}

static OPERATIONS: OnceLock<Mutex<HashMap<String, Arc<OperationControl>>>> = OnceLock::new();

fn operations() -> &'static Mutex<HashMap<String, Arc<OperationControl>>> {
    OPERATIONS.get_or_init(Mutex::default)
}

#[derive(Deserialize)]
struct Request {
    request_id: String,
    storage_path: PathBuf,
    domain_id: String,
    operation: Operation,
    #[serde(default)]
    local_root: Option<PathBuf>,
}

fn dispatch(input: &str) -> anyhow::Result<Value> {
    let request: Request = serde_json::from_str(input)?;
    let control = operations()
        .lock()
        .map_err(|_| anyhow::anyhow!("Operation registry is poisoned"))?
        .get(&request.request_id)
        .cloned()
        .ok_or_else(|| anyhow::anyhow!("Operation was not registered"))?;
    let request_id = request.request_id.clone();
    if let Some(root) = request.local_root.clone() {
        let _ = control.local_root.set(root);
    }
    let worker_control = control.clone();
    // libdispatch callback threads can have only ~512 KiB of stack. Do not build
    // or poll the deeply nested upload future on that foreign thread.
    let result = std::thread::Builder::new()
        .name("cloudreve-request".into())
        .stack_size(4 * 1024 * 1024)
        .spawn(move || run_request(request, worker_control))
        .context("Cannot start the File Provider request worker")
        .and_then(|worker| {
            worker
                .join()
                .map_err(|_| anyhow::anyhow!("File Provider request worker panicked"))?
        });
    let persisted = control
        .activity
        .lock()
        .map_err(|_| anyhow::anyhow!("Activity state is poisoned"))?
        .take()
        .map(|mut activity| activity.finish(&result))
        .transpose();
    operations()
        .lock()
        .map_err(|_| anyhow::anyhow!("Operation registry is poisoned"))?
        .remove(&request_id);
    persisted.context("Cannot persist synchronization history")?;
    result
}

fn run_request(request: Request, control: Arc<OperationControl>) -> anyhow::Result<Value> {
    *control
        .activity
        .lock()
        .map_err(|_| anyhow::anyhow!("Activity state is poisoned"))? =
        crate::activity::Activity::start(
            &request.storage_path,
            &request.domain_id,
            &request.request_id,
            &request.operation,
        )?;
    let store = DomainStore::open(&request.storage_path, &request.domain_id, &control.cancel)?;
    if let Some(activity) = control
        .activity
        .lock()
        .map_err(|_| anyhow::anyhow!("Activity state is poisoned"))?
        .as_mut()
    {
        activity.running()?;
    }
    let compensating = request.operation.compensating()
        || matches!(&request.operation, Operation::Create { contents: Some(_), .. }
            | Operation::Modify { contents: Some(_), .. })
        || matches!(&request.operation, Operation::Modify { id, .. }
                if store.state()?.mutations.contains_key(id));
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()?;
    runtime.block_on(async {
            if compensating {
                // Uploaders and compound mutations must finish cancellation cleanup.
                return backend::execute(store, request.operation, control.clone()).await;
            }
            tokio::select! {
                biased;
                _ = control.cancel.cancelled() => Err(ProviderError::new("cancelled", "Operation cancelled").into()),
                result = backend::execute(store, request.operation, control.clone()) => result,
            }
        })
}

fn output(value: Value) -> *mut c_char {
    // JSON serialization escapes embedded NULs.
    CString::new(value.to_string())
        .expect("JSON contained NUL")
        .into_raw()
}

#[cfg(target_os = "macos")]
static WATCHERS: OnceLock<Mutex<HashMap<String, crate::watcher::Watcher>>> = OnceLock::new();

#[cfg(target_os = "macos")]
#[unsafe(no_mangle)]
pub unsafe extern "C" fn crfp_watch_start(input: *const c_char) -> *mut c_char {
    let result = std::panic::catch_unwind(|| -> anyhow::Result<String> {
        anyhow::ensure!(!input.is_null(), "Missing watcher configuration");
        #[derive(Deserialize)]
        struct Config {
            storage_path: PathBuf,
            domain_id: String,
        }
        let config: Config = serde_json::from_slice(unsafe { CStr::from_ptr(input) }.to_bytes())?;
        let watcher = crate::watcher::Watcher::start(
            config.storage_path,
            config.domain_id,
            crate::watcher::Role::Extension,
        )?;
        let id = uuid::Uuid::new_v4().to_string();
        WATCHERS
            .get_or_init(Mutex::default)
            .lock()
            .map_err(|_| anyhow::anyhow!("Watcher registry is poisoned"))?
            .insert(id.clone(), watcher);
        Ok(id)
    })
    .unwrap_or_else(|_| Err(anyhow::anyhow!("Cannot start File Provider event receiver")));
    match result {
        Ok(id) => output(json!({ "value": id })),
        Err(error) => output(json!({ "error": ProviderError::from_error(&error) })),
    }
}

#[cfg(target_os = "macos")]
#[unsafe(no_mangle)]
pub unsafe extern "C" fn crfp_watch_stop(id: *const c_char) {
    if id.is_null() {
        return;
    }
    if let Ok(id) = unsafe { CStr::from_ptr(id) }.to_str()
        && let Some(watchers) = WATCHERS.get()
        && let Ok(mut watchers) = watchers.lock()
    {
        watchers.remove(id);
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn crfp_begin(id: *const c_char) -> bool {
    if id.is_null() {
        return false;
    }
    let Ok(id) = (unsafe { CStr::from_ptr(id) }).to_str() else {
        return false;
    };
    let Ok(mut operations) = operations().lock() else {
        return false;
    };
    if operations.contains_key(id) {
        return false;
    }
    operations.insert(id.into(), Arc::new(OperationControl::default()));
    true
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn crfp_call(input: *const c_char) -> *mut c_char {
    let result = std::panic::catch_unwind(|| -> anyhow::Result<Value> {
        anyhow::ensure!(!input.is_null(), "Missing request");
        dispatch(unsafe { CStr::from_ptr(input) }.to_str()?)
    })
    .unwrap_or_else(|_| Err(anyhow::anyhow!("File Provider backend panicked")));
    match result {
        Ok(value) => output(json!({ "value": value })),
        Err(error) => {
            tracing::error!(target: "file_provider", error = %error, "File Provider operation failed");
            output(json!({ "error": ProviderError::from_error(&error) }))
        }
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn crfp_cancel(id: *const c_char) {
    if id.is_null() {
        return;
    }
    if let Ok(id) = unsafe { CStr::from_ptr(id) }.to_str()
        && let Ok(operations) = operations().lock()
        && let Some(control) = operations.get(id)
    {
        control.cancel.cancel();
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn crfp_end(id: *const c_char) {
    if id.is_null() {
        return;
    }
    if let Ok(id) = unsafe { CStr::from_ptr(id) }.to_str()
        && let Ok(mut operations) = operations().lock()
    {
        operations.remove(id);
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn crfp_progress(id: *const c_char, total: *mut u64) -> u64 {
    if id.is_null() || total.is_null() {
        return 0;
    }
    if let Ok(id) = unsafe { CStr::from_ptr(id) }.to_str()
        && let Ok(operations) = operations().lock()
        && let Some(control) = operations.get(id)
    {
        unsafe { *total = control.total.load(Ordering::Relaxed) };
        if let Ok(mut activity) = control.activity.lock()
            && let Some(activity) = activity.as_mut()
            && let Err(error) = activity.sample(
                control.completed.load(Ordering::Relaxed),
                control.total.load(Ordering::Relaxed),
            )
        {
            tracing::error!(%error, "Cannot publish File Provider progress");
        }
        return control.completed.load(Ordering::Relaxed);
    }
    0
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn crfp_free(value: *mut c_char) {
    if !value.is_null() {
        drop(unsafe { CString::from_raw(value) });
    }
}
