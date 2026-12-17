use crate::{
    model::{Operation, ProviderError},
    store::{Snapshot, atomic_write, private_dir, private_file, read_json},
};
use anyhow::{Context, Result, ensure};
use cloudreve_api::models::uri::CrUri;
use cloudreve_sync::{
    TaskWithProgress,
    inventory::{TaskRecord, TaskStatus},
    tasks::{TaskKind, TaskProgress},
};
use serde_json::json;
use std::{
    fs::File,
    path::{Path, PathBuf},
    time::Instant,
};

pub(crate) struct Activity {
    path: PathBuf,
    _lease: File,
    record: TaskRecord,
    sampled: Instant,
    previous_bytes: u64,
}

impl Activity {
    pub fn start(
        root: &Path,
        domain: &str,
        id: &str,
        operation: &Operation,
    ) -> Result<Option<Self>> {
        ensure!(
            uuid::Uuid::parse_str(domain)?.to_string() == domain,
            "Invalid domain"
        );
        // Foundation's UUID.uuidString is uppercase; canonicalize filenames only.
        let id = uuid::Uuid::parse_str(id)?.to_string();
        let (kind, item_id, name, contents) = match operation {
            Operation::Fetch { id, .. } => ("download", Some(id.as_str()), None, None),
            Operation::Create {
                parent,
                name,
                contents,
                folder,
                ..
            } => (
                if *folder { "create_folder" } else { "upload" },
                Some(parent.as_str()),
                Some(name.as_str()),
                contents.as_ref(),
            ),
            Operation::Modify { id, contents, .. } => (
                if contents.is_some() {
                    "upload"
                } else {
                    "metadata"
                },
                Some(id.as_str()),
                None,
                contents.as_ref(),
            ),
            Operation::Delete { id, .. } => ("delete", Some(id.as_str()), None, None),
            Operation::Reconcile => ("reconcile", None, None, None),
            Operation::SyncItems { .. } => ("reconcile", None, None, None),
            _ => return Ok(None),
        };
        let directory = root.join(domain);
        let state_path = directory.join("state.json");
        let snapshot: Snapshot = if state_path.try_exists()? {
            read_json(&state_path)?
        } else {
            Snapshot::default()
        };
        let item = item_id.and_then(|id| snapshot.items.get(id));
        let display = match (item, name) {
            (Some(item), Some(name)) => CrUri::new(&item.uri)?.join(&[name]).path().clone(),
            (Some(item), None) => CrUri::new(&item.uri)?.path().clone(),
            (_, Some(name)) => name.into(),
            _ => item_id.unwrap_or("Cloudreve").into(),
        };
        let total = if let Some(path) = contents {
            i64::try_from(path.metadata()?.len()).context("File is too large")?
        } else if kind == "download" {
            item.map_or(0, |item| item.size)
        } else {
            0
        };
        let directory = directory.join("activity");
        private_dir(&directory)?;
        let lease = private_file(&directory.join(format!("{id}.lock")))?;
        lease.try_lock().context("Activity is already running")?;
        let now = chrono::Utc::now().timestamp();
        let record = TaskRecord {
            id: id.clone(),
            drive_id: domain.into(),
            task_type: kind.into(),
            local_path: display,
            status: TaskStatus::Pending,
            progress: 0.0,
            total_bytes: total,
            processed_bytes: 0,
            priority: 0,
            custom_state: Some(json!({
                "provider": true,
                "item_id": if name.is_none() { item_id } else { None },
                "speed_bytes_per_sec": 0,
            })),
            error: None,
            created_at: now,
            updated_at: now,
        };
        let activity = Self {
            path: directory.join(format!("{id}.json")),
            _lease: lease,
            record,
            sampled: Instant::now(),
            previous_bytes: 0,
        };
        atomic_write(&activity.path, &activity.record)?;
        Ok(Some(activity))
    }

    pub fn running(&mut self) -> Result<()> {
        self.record.status = TaskStatus::Running;
        atomic_write(&self.path, &self.record)
    }

    pub fn sample(&mut self, completed: u64, total: u64) -> Result<()> {
        let elapsed = self.sampled.elapsed();
        if elapsed.as_millis() < 500 {
            return Ok(());
        }
        let total = total.max(self.record.total_bytes as u64);
        self.record.processed_bytes = completed.min(i64::MAX as u64) as i64;
        self.record.total_bytes = total.min(i64::MAX as u64) as i64;
        self.record.progress = if total > 0 {
            (completed as f64 / total as f64).min(1.0)
        } else {
            0.0
        };
        if let Some(custom) = &mut self.record.custom_state {
            custom["speed_bytes_per_sec"] = json!(
                (completed.saturating_sub(self.previous_bytes) as f64 / elapsed.as_secs_f64())
                    as u64
            );
        }
        self.record.updated_at = chrono::Utc::now().timestamp();
        atomic_write(&self.path, &self.record)?;
        self.previous_bytes = completed;
        self.sampled = Instant::now();
        Ok(())
    }

    pub fn finish(&mut self, result: &Result<serde_json::Value>) -> Result<()> {
        self.record.updated_at = chrono::Utc::now().timestamp();
        match result {
            Ok(value) => {
                self.record.status = TaskStatus::Completed;
                if value.get("resolution").is_some() {
                    self.record.task_type = "conflict_resolution".into();
                }
                if value.get("kept_on_device").is_some() {
                    self.record.task_type = "remove_from_cloud".into();
                }
                self.record.progress = 1.0;
                self.record.processed_bytes = self.record.total_bytes;
                if let Some(custom) = &mut self.record.custom_state
                    && let Some(id) = value.get("id")
                {
                    custom["item_id"] = id.clone();
                }
            }
            Err(error) => {
                let error = ProviderError::from_error(error);
                if error.code == "excluded" {
                    std::fs::remove_file(&self.path)?;
                    std::fs::remove_file(self.path.with_extension("lock"))?;
                    return Ok(());
                }
                self.record.status = if error.code == "cancelled" {
                    TaskStatus::Cancelled
                } else {
                    TaskStatus::Failed
                };
                self.record.error = Some(error.message);
                if let Some(custom) = &mut self.record.custom_state {
                    custom["error_code"] = json!(error.code);
                    custom["conflict_id"] = json!(error.item.and_then(|item| item.conflict_id));
                }
            }
        }
        atomic_write(&self.path, &self.record)
    }
}

pub(crate) fn record_deletion(directory: &Path, domain: &str, path: &str) -> Result<()> {
    let directory = directory.join("activity");
    private_dir(&directory)?;
    let id = uuid::Uuid::new_v4().to_string();
    private_file(&directory.join(format!("{id}.lock")))?;
    let now = chrono::Utc::now().timestamp();
    atomic_write(
        &directory.join(format!("{id}.json")),
        &TaskRecord {
            id: id.clone(),
            drive_id: domain.into(),
            task_type: "delete".into(),
            local_path: path.into(),
            status: TaskStatus::Completed,
            progress: 1.0,
            total_bytes: 0,
            processed_bytes: 0,
            priority: 0,
            custom_state: None,
            error: None,
            created_at: now,
            updated_at: now,
        },
    )
}

pub(crate) fn recent(directory: &Path) -> Result<(Vec<TaskWithProgress>, Vec<TaskRecord>)> {
    let directory = directory.join("activity");
    if !directory.try_exists()? {
        return Ok((vec![], vec![]));
    }
    let maintenance = private_file(&directory.join("maintenance.lock"))?;
    maintenance.lock()?;
    let mut active = Vec::new();
    let mut finished = Vec::new();
    for entry in std::fs::read_dir(&directory)? {
        let path = entry?.path();
        if path.extension().is_none_or(|ext| ext != "json") {
            continue;
        }
        let mut record: TaskRecord = read_json(&path)?;
        if matches!(record.status, TaskStatus::Running | TaskStatus::Pending) {
            let lease = private_file(&path.with_extension("lock"))?;
            match lease.try_lock() {
                Ok(()) => {
                    // The writer may have committed completion after our first read.
                    record = read_json(&path)?;
                    if matches!(record.status, TaskStatus::Running | TaskStatus::Pending) {
                        // Interrupted, for example by a restart. macOS starts it again by itself,
                        // which adds a new entry, so this one did not fail.
                        std::fs::remove_file(&path)?;
                        std::fs::remove_file(path.with_extension("lock"))?;
                        continue;
                    }
                }

                Err(std::fs::TryLockError::WouldBlock) => {}
                Err(std::fs::TryLockError::Error(error)) => return Err(error.into()),
            }
        }
        if matches!(record.status, TaskStatus::Running | TaskStatus::Pending) {
            let speed = record
                .custom_state
                .as_ref()
                .and_then(|state| state["speed_bytes_per_sec"].as_u64())
                .unwrap_or(0);
            let progress = TaskKind::from_str(&record.task_type).map(|kind| TaskProgress {
                task_id: record.id.clone(),
                kind,
                local_path: record.local_path.clone(),
                progress: record.progress,
                processed_bytes: Some(record.processed_bytes),
                total_bytes: Some(record.total_bytes),
                speed_bytes_per_sec: speed,
                eta_seconds: None,
                custom_state: record.custom_state.clone(),
            });
            active.push(TaskWithProgress {
                task: record,
                live_progress: progress,
            });
        } else {
            finished.push((path, record));
        }
    }
    active.sort_by_key(|task| std::cmp::Reverse(task.task.updated_at));
    finished.sort_by_key(|(_, task)| std::cmp::Reverse(task.updated_at));
    for (path, _) in finished.iter().skip(100) {
        std::fs::remove_file(path)?;
        std::fs::remove_file(path.with_extension("lock"))?;
    }
    finished.truncate(100);
    Ok((
        active,
        finished.into_iter().map(|(_, record)| record).collect(),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn activity_is_readable_while_the_domain_is_locked_and_recovers_interrupted_operations() {
        let root = tempfile::tempdir().unwrap();
        let domain = uuid::Uuid::new_v4().to_string();
        let domain_store = crate::store::DomainStore::open(
            root.path(),
            &domain,
            &tokio_util::sync::CancellationToken::new(),
        )
        .unwrap();
        let file = root.path().join("local");
        std::fs::write(&file, b"data").unwrap();
        let operation = Operation::Create {
            request_id: "template".into(),
            parent: "root".into(),
            name: "file.txt".into(),
            folder: false,
            contents: Some(file),
        };
        let id = uuid::Uuid::new_v4().to_string().to_uppercase();
        let mut activity = Activity::start(root.path(), &domain, &id, &operation)
            .unwrap()
            .unwrap();
        activity.running().unwrap();
        activity.sampled -= std::time::Duration::from_secs(1);
        activity.sample(2, 4).unwrap();
        let (active, _) = recent(&domain_store.directory).unwrap();
        assert_eq!(active[0].task.progress, 0.5);
        assert_eq!(active[0].task.processed_bytes, 2);
        activity.finish(&Ok(json!({"id":"0:file"}))).unwrap();
        drop(activity);
        let (active, finished) = recent(&domain_store.directory).unwrap();
        assert!(active.is_empty());
        assert_eq!(finished[0].status, TaskStatus::Completed);
        assert_eq!(
            finished[0].custom_state.as_ref().unwrap()["item_id"],
            "0:file"
        );
        let interrupted = Activity::start(
            root.path(),
            &domain,
            &uuid::Uuid::new_v4().to_string(),
            &operation,
        )
        .unwrap();
        drop(interrupted);
        let (active, finished) = recent(&domain_store.directory).unwrap();
        assert!(active.is_empty());
        assert_eq!(finished.len(), 1);
    }
}
