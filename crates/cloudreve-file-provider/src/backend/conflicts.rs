use super::*;
use crate::model::{ConflictChoice, ConflictRecord};

impl Session {
    async fn save_conflict(
        &mut self,
        mut remote: Item,
        contents: &Path,
        base_content: &str,
        base_metadata: &str,
        message: &str,
    ) -> Result<Value> {
        ensure!(!remote.folder, "Content conflict recovery only supports regular files");
        remote.mark_conflict(None);
        let metadata = tokio::fs::symlink_metadata(contents).await?;
        ensure!(
            metadata.is_file(),
            "Cannot preserve nonregular conflict contents"
        );
        let directory = self.store.directory.join("conflicts");
        crate::store::private_dir(&directory)?;
        let id = uuid::Uuid::new_v4().to_string();
        let temporary = tempfile::NamedTempFile::new_in(&directory)?;
        let mut source = tokio::fs::File::open(contents).await?;
        let mut target = tokio::fs::File::from_std(temporary.reopen()?);
        tokio::io::copy(&mut source, &mut target).await?;
        target.sync_all().await?;
        drop(target);
        let digest = content_digest(temporary.path()).await?;
        ensure!(
            digest == content_digest(contents).await?,
            "Local contents changed while preserving the conflict"
        );
        temporary
            .persist_noclobber(directory.join(format!("{id}.data")))
            .map_err(|error| error.error)?;
        let record = ConflictRecord {
            id,
            remote: remote.clone(),
            digest,
            local_size: metadata.len(),
            base_content: base_content.into(),
            base_metadata: base_metadata.into(),
            choice: None,
            resolved: None,
            error: message.into(),
        };
        // The archive remains available even if newer local edits create another conflict.
        atomic_write(&directory.join(format!("{}.json", record.id)), &record)?;
        self.state.conflicts.insert(remote.id.clone(), record);
        self.state.upsert(remote.clone());
        self.store.save_state(&self.state)?;
        Err(ProviderError::new("conflict", message)
            .with_item(self.state.items[&remote.id].clone())
            .into())
    }

    pub(super) async fn modify_content(
        &mut self,
        mut remote: Item,
        base_content: &str,
        base_metadata: &str,
        contents: &Path,
    ) -> Result<Value> {
        remote.mark_conflict(None);
        if let Some(record) = self.state.conflicts.get(&remote.id).cloned() {
            let digest = content_digest(contents).await?;
            if let Some(resolved) = &record.resolved {
                if digest == record.digest
                    && remote
                        .check_version(&resolved.content_version, &resolved.metadata_version)
                        .is_ok()
                    && base_content == record.base_content
                {
                    return resolution_result(
                        remote,
                        record
                            .choice
                            .context("Resolved conflict is missing its decision")?,
                    );
                }
                self.state.conflicts.remove(&remote.id);
            } else {
                if digest != record.digest
                    || remote
                        .check_version(
                            &record.remote.content_version,
                            &record.remote.metadata_version,
                        )
                        .is_err()
                {
                    return self.save_conflict(remote, contents, base_content, base_metadata,
                        "The local or remote version changed. Review the conflict again before applying a choice.").await;
                }
                let Some(choice) = record.choice else {
                    return Err(ProviderError::new("conflict", &record.error)
                        .with_item(self.state.items[&remote.id].clone())
                        .into());
                };
                let backup = self
                    .store
                    .directory
                    .join("conflicts")
                    .join(format!("{}.data", uuid::Uuid::parse_str(&record.id)?));
                ensure!(
                    content_digest(&backup).await? == record.digest,
                    "The preserved conflict version is damaged"
                );
                match choice {
                    ConflictChoice::KeepRemote => {}
                    ConflictChoice::OverwriteRemote => {
                        if let Err(error) = self.upload(&remote, &backup).await {
                            if ProviderError::from_error(&error).code == "conflict" {
                                let current = self.resolve(&remote.id).await?;
                                return self.save_conflict(current, contents, base_content, base_metadata,
                                    "The remote version changed during upload; the conflict remains unresolved.").await;
                            }
                            return Err(error);
                        }
                        remote = self.resolve(&remote.id).await?;
                        remote.mark_conflict(None);
                    }
                    ConflictChoice::SaveAsNew => {
                        let name = conflict_copy_name(&remote.name, &record.id);
                        self.create(
                            &format!("conflict-{}", record.id),
                            &remote.parent_id,
                            &name,
                            false,
                            Some(&backup),
                        )
                        .await?;
                        let current = self.resolve(&remote.id).await?;
                        if current
                            .check_version(&remote.content_version, &remote.metadata_version)
                            .is_err()
                        {
                            return self.save_conflict(current, contents, base_content, base_metadata,
                                "The copy was saved, but the original changed again. Review before replacing local contents.").await;
                        }
                    }
                }
                let saved = self
                    .state
                    .conflicts
                    .get_mut(&remote.id)
                    .context("Conflict recovery record disappeared")?;
                saved.resolved = Some(remote.clone());
                self.state.upsert(remote.clone());
                self.store.save_state(&self.state)?;
                return resolution_result(remote, choice);
            }
        }
        if remote.check_version(base_content, base_metadata).is_err() {
            return self.save_conflict(remote, contents, base_content, base_metadata,
                "The remote file changed while this version was edited locally. The local version has been preserved.").await;
        }
        if let Err(error) = self.upload(&remote, contents).await {
            if ProviderError::from_error(&error).code == "conflict" {
                let current = self.resolve(&remote.id).await?;
                return self.save_conflict(current, contents, base_content, base_metadata,
                    "The server rejected this upload because its version changed. The local version has been preserved.").await;
            }
            return Err(error);
        }
        Ok(serde_json::to_value(self.resolve(&remote.id).await?)?)
    }
}

fn resolution_result(item: Item, choice: ConflictChoice) -> Result<Value> {
    let mut result = serde_json::to_value(item)?;
    result["resolution"] = serde_json::to_value(choice)?;
    Ok(result)
}

fn conflict_copy_name(name: &str, id: &str) -> String {
    let path = Path::new(name);
    let stem = path
        .file_stem()
        .and_then(|value| value.to_str())
        .unwrap_or(name);
    let suffix = format!(" (conflict {})", &id[..8]);
    match path.extension().and_then(|value| value.to_str()) {
        Some(extension) => format!("{stem}{suffix}.{extension}"),
        None => format!("{name}{suffix}"),
    }
}
