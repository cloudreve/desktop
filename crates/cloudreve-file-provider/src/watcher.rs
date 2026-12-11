use crate::{
    backend,
    ffi::OperationControl,
    native,
    store::{DomainStore, private_dir, private_file},
};
use anyhow::{Context, Result, ensure};
use cloudreve_api::models::explorer::FileEvent;
use serde_json::json;
use std::{
    fs::File,
    future::Future,
    path::{Path, PathBuf},
    sync::{Arc, OnceLock},
    time::Duration,
};
use tokio::sync::Notify;

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Role {
    Host,
    Extension,
}

pub(crate) struct Watcher {
    control: Arc<OperationControl>,
    wake: Arc<Notify>,
    task: tokio::task::JoinHandle<()>,
}

impl Drop for Watcher {
    fn drop(&mut self) {
        self.control.cancel.cancel();
        self.task.abort();
    }
}

impl Watcher {
    pub fn start(root: PathBuf, domain: String, role: Role) -> Result<Self> {
        ensure!(
            uuid::Uuid::parse_str(&domain)?.to_string() == domain,
            "Invalid domain identifier"
        );
        private_dir(&root.join(&domain))?;
        static RUNTIME: OnceLock<tokio::runtime::Runtime> = OnceLock::new();
        if RUNTIME.get().is_none() {
            let runtime = tokio::runtime::Builder::new_multi_thread()
                .worker_threads(2)
                .enable_all()
                .thread_name("cloudreve-events")
                .build()?;
            if let Err(runtime) = RUNTIME.set(runtime) {
                runtime.shutdown_background();
            }
        }
        let control = Arc::new(OperationControl::default());
        let wake = Arc::new(Notify::new());
        let signal_domain = domain.clone();
        let task = RUNTIME.get().context("Missing event runtime")?.spawn(run(
            root,
            domain,
            role,
            control.clone(),
            wake.clone(),
            move || native::call_async::<bool>(json!({ "kind": "signal", "id": signal_domain })),
        ));
        Ok(Self {
            control,
            wake,
            task,
        })
    }

    pub fn wake(&self) {
        self.wake.notify_one();
    }
}

fn try_host_lease(root: &Path, domain: &str) -> Result<Option<File>> {
    try_lease(&root.join(domain).join("host-watcher.lock"))
}

fn try_lease(path: &Path) -> Result<Option<File>> {
    let file = private_file(path)?;
    match file.try_lock() {
        Ok(()) => Ok(Some(file)),
        Err(std::fs::TryLockError::WouldBlock) => Ok(None),
        Err(std::fs::TryLockError::Error(error)) => Err(error.into()),
    }
}

async fn wait_for_host(root: &Path, domain: &str, role: Role) -> Result<()> {
    if role == Role::Host {
        std::future::pending::<()>().await;
    }
    loop {
        if try_host_lease(root, domain)?.is_none() {
            return Ok(());
        }
        tokio::time::sleep(Duration::from_secs(2)).await;
    }
}

async fn open_store(
    root: &Path,
    domain: &str,
    control: &Arc<OperationControl>,
) -> Result<DomainStore> {
    let root = root.to_path_buf();
    let domain = domain.to_string();
    let cancel = control.cancel.clone();
    tokio::task::spawn_blocking(move || DomainStore::open(&root, &domain, &cancel)).await?
}

async fn mark_dirty(root: &Path, domain: &str, control: &Arc<OperationControl>) -> Result<()> {
    let store = open_store(root, domain, control).await?;
    let mut state = store.state()?;
    state.needs_reconcile = true;
    store.save_state(&state)
}

async fn report(domain: &str, error: &anyhow::Error) {
    tracing::warn!(drive = domain, %error, "Remote change subscription failed");
    if let Err(log_error) = native::call_async::<bool>(json!({
        "kind": "log", "message": format!("Drive {domain}: {error:#}"),
    }))
    .await
    {
        eprintln!(
            "Cannot report File Provider subscription error: {log_error}; original: {error:#}"
        );
    }
}

pub(crate) async fn run<F, Fut>(
    root: PathBuf,
    domain: String,
    role: Role,
    control: Arc<OperationControl>,
    wake: Arc<Notify>,
    signal: F,
) where
    F: Fn() -> Fut + Send + Sync,
    Fut: Future<Output = Result<bool>> + Send,
{
    let client_id = uuid::Uuid::new_v4().to_string();
    let mut host_lease = None;
    let mut delay = Duration::from_secs(1);
    loop {
        if control.cancel.is_cancelled() {
            return;
        }
        let ownership = try_host_lease(&root, &domain);
        match (role, ownership) {
            (Role::Host, Ok(lease)) if host_lease.is_none() => {
                host_lease = lease;
                if host_lease.is_none() {
                    tokio::select! {
                        _ = control.cancel.cancelled() => return,
                        _ = tokio::time::sleep(Duration::from_secs(2)) => continue,
                    }
                }
            }
            (Role::Extension, Ok(None)) => {
                tokio::select! {
                    _ = control.cancel.cancelled() => return,
                    _ = tokio::time::sleep(Duration::from_secs(2)) => continue,
                }
            }
            (_, Err(error)) => {
                report(&domain, &error).await;
                tokio::select! {
                    _ = control.cancel.cancelled() => return,
                    _ = tokio::time::sleep(Duration::from_secs(5)) => continue,
                }
            }
            _ => {}
        }
        // File Provider may instantiate multiple extensions for the same domain.
        // The host's priority lease requests takeover; this lease permits only
        // one receiver to connect and update the journal at a time.
        let receiver_lease = match try_lease(&root.join(&domain).join("event-receiver.lock")) {
            Ok(Some(lease)) => lease,
            result => {
                if let Err(error) = result {
                    report(&domain, &error).await;
                }
                tokio::select! {
                    _ = control.cancel.cancelled() => return,
                    _ = tokio::time::sleep(Duration::from_secs(2)) => continue,
                }
            }
        };
        let result = tokio::select! {
            biased;
            _ = control.cancel.cancelled() => return,
            _ = wake.notified() => { delay = Duration::from_secs(1); continue; }
            result = wait_for_host(&root, &domain, role) => {
                if let Err(error) = result { report(&domain, &error).await; }
                continue;
            }
            result = watch_connection(&root, &domain, &client_id, control.clone(), &signal) => result,
        };
        drop(receiver_lease);
        match result {
            Ok(()) => {
                delay = Duration::from_secs(1);
            }
            Err(error) => {
                if let Err(state_error) = mark_dirty(&root, &domain, &control).await {
                    report(&domain, &state_error).await;
                }
                report(&domain, &error).await;
                tokio::select! {
                    _ = control.cancel.cancelled() => return,
                    _ = wake.notified() => {}
                    _ = tokio::time::sleep(delay) => {}
                }
                delay = (delay * 2).min(Duration::from_secs(60));
            }
        }
    }
}

pub(crate) async fn watch_connection<F, Fut>(
    root: &Path,
    domain: &str,
    client_id: &str,
    control: Arc<OperationControl>,
    signal: &F,
) -> Result<()>
where
    F: Fn() -> Fut,
    Fut: Future<Output = Result<bool>>,
{
    let store = open_store(root, domain, &control).await?;
    let mut state = store.state()?;
    state.needs_reconcile = true;
    store.save_state(&state)?;
    // Subscribe before reconciling so changes during the scan remain in the stream.
    // The credential lock is released once the authenticated connection is open.
    let (mut subscription, subscribed_uri) = tokio::time::timeout(
        Duration::from_secs(30),
        backend::subscribe(&store, client_id),
    )
    .await
    .context("Timed out connecting to file events")??;
    drop(store);
    let subscribed = tokio::time::timeout(Duration::from_secs(30), async {
        loop {
            match subscription
                .next_event()
                .await?
                .context("File event stream closed before subscription")?
            {
                FileEvent::Subscribed | FileEvent::Resumed => return Ok::<_, anyhow::Error>(true),
                FileEvent::ReconnectRequired => return Ok(false),
                _ => {}
            }
        }
    })
    .await
    .context("Timed out waiting for file event subscription")??;
    if !subscribed {
        return Ok(());
    }
    backend::reconcile(open_store(root, domain, &control).await?, control.clone()).await?;
    let store = open_store(root, domain, &control).await?;
    let scope_changed = store
        .state()?
        .items
        .get(crate::model::ROOT)
        .is_some_and(|item| item.uri != subscribed_uri);
    drop(store);
    signal().await?;
    // The old path can still exist but now refer to a replacement folder.
    // Reconcile discovers the actual root; reconnect before trusting its events.
    if scope_changed {
        return Ok(());
    }
    loop {
        let event = tokio::time::timeout(Duration::from_secs(90), subscription.next_event())
            .await
            .context("File event stream stopped sending heartbeats")??
            .context("File event stream closed")?;
        match event {
            FileEvent::Subscribed | FileEvent::Resumed => {
                backend::reconcile(open_store(root, domain, &control).await?, control.clone())
                    .await?;
                signal().await?;
            }
            FileEvent::Event(events) => {
                for event in &events {
                    tracing::debug!(
                        drive = domain,
                        remote_id = event.file_id,
                        event_type = ?event.event_type,
                        "Received remote file event"
                    );
                }
                let store = open_store(root, domain, &control).await?;
                let previous = store.state()?.anchor();
                let scope_changed = backend::apply_events(store, events, control.clone()).await?;
                let store = open_store(root, domain, &control).await?;
                let state = store.state()?;
                let changed = state.anchor() != previous;
                let scope_changed = scope_changed || state.items
                    .get(crate::model::ROOT)
                    .is_some_and(|item| item.uri != subscribed_uri);
                drop(store);
                tracing::debug!(drive = domain, changed, "Applied remote file events");
                if changed {
                    signal().await?;
                }
                if scope_changed {
                    return Ok(());
                }
            }
            FileEvent::ReconnectRequired => return Ok(()),
            FileEvent::KeepAlive => {
                // A manual refresh or metadata request in another process can move the root.
                let store = open_store(root, domain, &control).await?;
                if store.state()?.items.get(crate::model::ROOT)
                    .is_some_and(|item| item.uri != subscribed_uri)
                {
                    return Ok(());
                }
            }
        }
    }
}
