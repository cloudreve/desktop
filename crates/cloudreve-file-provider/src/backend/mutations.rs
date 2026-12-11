use super::{Session, content_digest, within};
use crate::model::{
    Item, MutationPhase, MutationRecord, MutationStep, ProviderError, validate_name,
};
use anyhow::{Context, Result, ensure};
use cloudreve_api::{
    api::ExplorerApi,
    models::{
        explorer::{MoveFileService, RenameFileService},
        uri::CrUri,
    },
};
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::{
    path::{Path, PathBuf},
    time::Duration,
};

fn same_version(left: &Item, right: &Item) -> bool {
    left.id == right.id
        && left.content_version == right.content_version
        && left.metadata_version == right.metadata_version
}

fn same_contents_and_location(left: &Item, right: &Item) -> bool {
    left.id == right.id
        && left.content_version == right.content_version
        && left.parent_id == right.parent_id
        && left.name == right.name
}

fn inverse(step: &MutationStep, before: &Item) -> Option<MutationStep> {
    match step {
        MutationStep::Rename { .. } => Some(MutationStep::Rename {
            name: before.name.clone(),
        }),
        MutationStep::Move { .. } => Some(MutationStep::Move {
            parent: before.parent_id.clone(),
        }),
        MutationStep::Upload => None,
    }
}

fn step_applied(step: &MutationStep, before: &Item, current: &Item) -> bool {
    if current.id != before.id || current.content_version != before.content_version {
        return false;
    }
    match step {
        MutationStep::Rename { name } => {
            current.name == *name && current.parent_id == before.parent_id
        }
        MutationStep::Move { parent } => {
            current.parent_id == *parent && current.name == before.name
        }
        MutationStep::Upload => false,
    }
}

impl Session {
    #[allow(clippy::too_many_arguments)]
    pub(super) async fn modify_compound(
        &mut self,
        mut current: Item,
        base_content: &str,
        base_metadata: &str,
        name: Option<String>,
        parent: Option<String>,
        contents: Option<PathBuf>,
    ) -> Result<Value> {
        if let Some(name) = &name {
            validate_name(name)?;
        }
        let digest = if let Some(path) = &contents {
            tokio::select! {
                _ = self.control.cancel.cancelled() => return Err(ProviderError::new("cancelled", "Operation cancelled").into()),
                digest = content_digest(path) => Some(digest?),
            }
        } else {
            None
        };
        let key = format!(
            "{:x}",
            Sha256::digest(serde_json::to_vec(&(
                &current.id,
                base_content,
                base_metadata,
                &name,
                &parent,
                digest,
            ))?)
        );
        let mut accepted_rollback = false;
        if let Some(mut previous) = self.state.mutations.get(&current.id).cloned() {
            if matches!(
                previous.phase,
                MutationPhase::Applying | MutationPhase::RollingBack
            ) {
                let recovery = self.rollback_bounded(&mut previous).await;
                if let Err(error) = recovery {
                    return Err(self.rollback_error(
                        &mut previous,
                        "Interrupted operation",
                        error,
                    )?);
                }
                current = previous.expected.clone();
            }
            if previous.phase == MutationPhase::Failed
                && same_contents_and_location(&current, &previous.original)
            {
                previous.expected = current.clone();
                previous.phase = MutationPhase::RolledBack;
                previous.pending = None;
                previous.undo.clear();
                self.save_mutation(&previous)?;
            }
            if previous.phase == MutationPhase::Committed && previous.key == key {
                ensure!(
                    same_version(&current, &previous.expected),
                    ProviderError::new(
                        "conflict",
                        "Remote item changed after this operation completed"
                    )
                    .with_item(current)
                );
                return Ok(serde_json::to_value(previous.expected)?);
            }
            accepted_rollback = previous.phase == MutationPhase::RolledBack
                && previous.base_content == base_content
                && previous.base_metadata == base_metadata
                && same_version(&current, &previous.expected);
            if previous.phase == MutationPhase::Failed
                && current.check_version(base_content, base_metadata).is_err()
            {
                return Err(ProviderError::new(
                    "rollback_failed",
                    previous
                        .error
                        .unwrap_or_else(|| "A previous rollback needs manual recovery".into()),
                )
                .with_item(current)
                .into());
            }
        }
        if !accepted_rollback {
            current.check_version(base_content, base_metadata)?;
        }
        ensure!(
            !self.control.cancel.is_cancelled(),
            ProviderError::new("cancelled", "Operation cancelled")
        );
        // Resolve and validate the target before any remote mutation.
        if let Some(parent) = &parent {
            let cancel = self.control.cancel.clone();
            let target = tokio::select! {
                _ = cancel.cancelled() => return Err(ProviderError::new("cancelled", "Operation cancelled").into()),
                target = self.resolve(parent) => target?,
            };
            ensure!(
                target.folder && !within(&current.uri, &target.uri)?,
                ProviderError::new("conflict", "Invalid destination or directory cycle")
            );
        }
        let mut record = MutationRecord {
            key,
            base_content: base_content.into(),
            base_metadata: base_metadata.into(),
            original: current.clone(),
            expected: current,
            undo: Vec::new(),
            pending: None,
            phase: MutationPhase::Applying,
            error: None,
        };
        self.save_mutation(&record)?;
        let mut steps = Vec::new();
        if let Some(parent) = parent.filter(|parent| *parent != record.expected.parent_id) {
            steps.push(MutationStep::Move { parent });
        }
        if let Some(name) = name.filter(|name| *name != record.expected.name) {
            steps.push(MutationStep::Rename { name });
        }
        // Upload last: a failed rename/move never requires restoring file contents.
        if contents.is_some() {
            steps.push(MutationStep::Upload);
        }
        let result = self
            .apply_steps(&mut record, steps, contents.as_deref())
            .await;
        match result {
            Ok(()) => Ok(serde_json::to_value(record.expected)?),
            Err(error) => {
                let original_error = ProviderError::from_error(&error);
                let message = format!("{error:#}");
                record.error = Some(message.clone());
                if record.phase == MutationPhase::Committed {
                    return Err(self.rollback_error(&mut record, &message,
                        anyhow::anyhow!("Remote operation completed but its acknowledgement could not be persisted"))?);
                }
                match self.rollback_bounded(&mut record).await {
                    Ok(()) => {
                        self.save_mutation(&record)?;
                        Err(ProviderError {
                            code: original_error.code,
                            message: format!(
                                "{message}. Completed metadata changes were rolled back."
                            ),
                            item: original_error.item,
                        }
                        .into())
                    }
                    Err(rollback) => Err(self.rollback_error(&mut record, &message, rollback)?),
                }
            }
        }
    }

    fn save_mutation(&mut self, record: &MutationRecord) -> Result<()> {
        self.state
            .mutations
            .insert(record.original.id.clone(), record.clone());
        self.store.save_state(&self.state)
    }

    fn rollback_error(
        &mut self,
        record: &mut MutationRecord,
        original: &str,
        error: anyhow::Error,
    ) -> Result<anyhow::Error> {
        record.phase = MutationPhase::Failed;
        let message = format!(
            "Operation failed: {original}. Rollback failed: {error:#}. Remote changes may remain at {}; inspect the remote item before retrying.",
            record.expected.uri
        );
        record.error = Some(message.clone());
        if let Err(persist) = self.save_mutation(record) {
            return Ok(ProviderError::new(
                "rollback_failed",
                format!("{message} Recovery journal could not be saved: {persist:#}"),
            )
            .with_item(record.expected.clone())
            .into());
        }
        Ok(ProviderError::new("rollback_failed", message)
            .with_item(record.expected.clone())
            .into())
    }

    async fn apply_steps(
        &mut self,
        record: &mut MutationRecord,
        steps: Vec<MutationStep>,
        contents: Option<&Path>,
    ) -> Result<()> {
        for step in steps {
            record.pending = Some(step.clone());
            self.save_mutation(record)?;
            let before = record.expected.clone();
            let cancel = self.control.cancel.clone();
            let operation = async {
                if step == MutationStep::Upload {
                    self.upload(&before, contents.context("Missing upload contents")?)
                        .await?;
                    self.resolve(&before.id).await
                } else {
                    tokio::time::timeout(
                        Duration::from_secs(60),
                        self.apply_metadata(&before, &step),
                    )
                    .await
                    .context("Mutation request timed out")?
                }
            };
            let after = tokio::select! {
                biased;
                _ = cancel.cancelled() => return Err(ProviderError::new("cancelled", "Operation cancelled").into()),
                result = operation => result?,
            };
            ensure!(
                step == MutationStep::Upload || after.content_version == before.content_version,
                ProviderError::new("conflict", "Another client changed the contents during a metadata step; the upload was not rebased onto that version")
                    .with_item(after.clone())
            );
            if let Some(undo) = inverse(&step, &before) {
                record.undo.push(undo);
            }
            record.expected = after;
            record.pending = None;
            if step == MutationStep::Upload {
                record.phase = MutationPhase::Committed;
            }
            self.save_mutation(record)?;
        }
        record.phase = MutationPhase::Committed;
        self.save_mutation(record)
    }

    async fn apply_metadata(&mut self, before: &Item, step: &MutationStep) -> Result<Item> {
        match step {
            MutationStep::Rename { name } => {
                let result = self
                    .client
                    .rename_file(&RenameFileService {
                        uri: before.uri.clone(),
                        new_name: name.clone(),
                    })
                    .await;
                let file = match result {
                    Ok(file) => file,
                    Err(error) => {
                        let destination =
                            CrUri::new(&before.uri)?.parent()?.join(&[name]).to_string();
                        return Err(self
                            .mutation_error(error, &destination, &before.parent_id)
                            .await);
                    }
                };
                let item = Item::from_remote(&file, before.parent_id.clone(), false)?;
                ensure!(
                    item.id == before.id && item.name == *name,
                    "Rename returned an unexpected item"
                );
                self.cache_item(item.clone())?;
                Ok(item)
            }
            MutationStep::Move { parent } => {
                let target = self.resolve(parent).await?;
                ensure!(
                    target.folder && !within(&before.uri, &target.uri)?,
                    "Invalid move destination"
                );
                if let Err(error) = self
                    .client
                    .move_files(&MoveFileService {
                        uris: vec![before.uri.clone()],
                        dst: target.uri.clone(),
                        copy: Some(false),
                    })
                    .await
                {
                    let destination = CrUri::new(&target.uri)?.join(&[&before.name]).to_string();
                    return Err(self.mutation_error(error, &destination, parent).await);
                }
                let item = self.resolve(&before.id).await?;
                ensure!(
                    item.parent_id == *parent,
                    "Move did not reach the expected destination"
                );
                Ok(item)
            }
            MutationStep::Upload => {
                anyhow::bail!("Content cannot be undone without an unambiguous committed version")
            }
        }
    }

    async fn rollback_bounded(&mut self, record: &mut MutationRecord) -> Result<()> {
        tokio::time::timeout(Duration::from_secs(15), self.rollback(record))
            .await
            .context("Rollback timed out")?
    }

    async fn rollback(&mut self, record: &mut MutationRecord) -> Result<()> {
        let was_rolling_back = record.phase == MutationPhase::RollingBack;
        if let Some(pending) = record.pending.clone() {
            let current = self.resolve(&record.original.id).await?;
            if same_contents_and_location(&record.expected, &current) {
                // The failed request did not change observable contents/location.
            } else if step_applied(&pending, &record.expected, &current) {
                if was_rolling_back {
                    record.undo.pop().context("Missing pending compensation")?;
                } else if let Some(undo) = inverse(&pending, &record.expected) {
                    record.undo.push(undo);
                }
            } else {
                anyhow::bail!(
                    "The interrupted step has an ambiguous outcome or another client changed the item; refusing to overwrite it"
                );
            }
            record.expected = current;
            record.pending = None;
        }
        record.phase = MutationPhase::RollingBack;
        self.save_mutation(record)?;
        while let Some(step) = record.undo.last().cloned() {
            let current = self.resolve(&record.original.id).await?;
            ensure!(
                same_version(&current, &record.expected),
                "Remote item changed before compensation"
            );
            record.pending = Some(step.clone());
            self.save_mutation(record)?;
            record.expected = self.apply_metadata(&current, &step).await?;
            record.undo.pop();
            record.pending = None;
            self.save_mutation(record)?;
        }
        ensure!(
            same_contents_and_location(&record.original, &record.expected),
            "Compensation did not restore the original state"
        );
        record.phase = MutationPhase::RolledBack;
        self.save_mutation(record)
    }
}
