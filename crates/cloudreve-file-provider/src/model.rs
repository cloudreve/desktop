use cloudreve_api::{
    boolset::Boolset,
    models::explorer::{FileResponse, file_permission, navigator_capability as cap},
};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::path::PathBuf;

pub const ROOT: &str = "root";
pub const WORKING_SET: &str = "working-set";

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
pub struct Item {
    pub id: String,
    pub remote_id: String,
    pub parent_id: String,
    pub name: String,
    pub uri: String,
    pub folder: bool,
    pub size: i64,
    pub created: String,
    pub modified: String,
    pub content_version: String,
    pub metadata_version: String,
    pub readable: bool,
    pub writable: bool,
    pub renameable: bool,
    pub reparentable: bool,
    pub deletable: bool,
    pub creatable: bool,
    #[serde(default)]
    pub shared: bool,
    #[serde(default)]
    pub no_access: bool,
    #[serde(default)]
    pub conflict_id: Option<String>,
    #[serde(default)]
    pub keep_downloaded: bool,
}

impl Item {
    pub fn from_remote(file: &FileResponse, parent_id: String, root: bool) -> anyhow::Result<Self> {
        anyhow::ensure!(
            !file.id.is_empty(),
            "Server returned an empty item identity"
        );
        anyhow::ensure!(file.size >= 0, "Server returned a negative file size");
        let permission = file
            .permission
            .as_deref()
            .filter(|value| !value.is_empty())
            .map(Boolset::from_base64)
            .transpose()?;
        let capability = file
            .capability
            .as_deref()
            .map(Boolset::from_base64)
            .transpose()?;
        let allowed = |bit: i32| capability.as_ref().is_some_and(|c| c.enabled(bit as usize));
        let permitted = |bit| permission.as_ref().is_none_or(|p| p.enabled(bit));
        let folder = file.file_type == 1;
        anyhow::ensure!(
            folder || file.file_type == 0,
            "Unsupported remote item type"
        );
        let content_version = file.primary_entity.clone().unwrap_or_default();
        let shared = file.shared.unwrap_or(false);
        let no_access = permission
            .as_ref()
            .is_some_and(|permission| !permission.enabled(file_permission::READ as usize));
        let mut metadata = Sha256::new();
        metadata.update(serde_json::to_vec(&(
            &file.name,
            &parent_id,
            &file.updated_at,
            &file.permission,
            &file.capability,
            file.size,
        ))?);
        // Preserve existing versions for unbadged items across the upgrade.
        if shared || no_access {
            metadata.update([u8::from(shared), u8::from(no_access)]);
        }
        let metadata_version = format!("{:x}", metadata.finalize());
        Ok(Self {
            id: if root {
                ROOT.into()
            } else {
                format!("{}:{}", file.file_type, file.id)
            },
            remote_id: file.id.clone(),
            parent_id,
            name: file.name.clone(),
            uri: file.path.clone(),
            folder,
            size: file.size,
            created: file.created_at.clone(),
            modified: file.updated_at.clone(),
            content_version,
            metadata_version,
            readable: allowed(if folder {
                cap::LIST_CHILDREN
            } else {
                cap::DOWNLOAD_FILE
            }) && permitted(0),
            writable: !root && allowed(cap::UPLOAD_FILE) && permitted(1),
            renameable: !root && allowed(cap::RENAME_FILE) && permitted(1),
            reparentable: !root && allowed(cap::LOCK_FILE) && permitted(1),
            deletable: !root && allowed(cap::SOFT_DELETE) && permitted(3),
            creatable: folder && allowed(cap::CREATE_FILE) && permitted(2),
            shared,
            no_access,
            conflict_id: None,
            keep_downloaded: false,
        })
    }

    pub fn check_version(&self, content: &str, metadata: &str) -> anyhow::Result<()> {
        if self.content_version != content
            || self.metadata_version.split(':').next() != metadata.split(':').next()
        {
            return Err(ProviderError::new(
                "conflict",
                "Remote item changed; local edits were not overwritten",
            )
            .with_item(self.clone())
            .into());
        }
        Ok(())
    }

    /// Both marks are local, so they follow the remote metadata version.
    pub(crate) fn mark(&mut self, conflict: Option<String>, keep_downloaded: bool) {
        self.metadata_version = self
            .metadata_version
            .split(':')
            .next()
            .unwrap_or_default()
            .into();
        if let Some(id) = &conflict {
            self.metadata_version.push_str(&format!(":{id}"));
        }
        if keep_downloaded {
            self.metadata_version.push_str(":keep");
        }
        self.conflict_id = conflict;
        self.keep_downloaded = keep_downloaded;
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Operation {
    Anchor,
    Reconcile,
    IgnoredItems,
    SyncItems {
        ids: Vec<String>,
        #[serde(default)]
        parents: bool,
    },
    ConflictStatus {
        id: String,
    },
    ChooseConflict {
        id: String,
        conflict_id: String,
        choice: ConflictChoice,
    },
    Enumerate {
        container: String,
    },
    Changes {
        container: String,
        anchor: String,
    },
    Item {
        id: String,
    },
    WebUrl {
        id: String,
    },
    Fetch {
        id: String,
        version: Option<String>,
        destination: PathBuf,
    },
    Thumbnail {
        id: String,
        destination: PathBuf,
    },
    Create {
        request_id: String,
        parent: String,
        name: String,
        folder: bool,
        contents: Option<PathBuf>,
    },
    Modify {
        id: String,
        content_version: String,
        metadata_version: String,
        name: Option<String>,
        parent: Option<String>,
        contents: Option<PathBuf>,
    },
    Delete {
        id: String,
        content_version: String,
        metadata_version: String,
        recursive: bool,
    },
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum ConflictChoice {
    KeepRemote,
    OverwriteRemote,
    SaveAsNew,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub(crate) struct ConflictRecord {
    pub id: String,
    pub remote: Item,
    pub digest: String,
    pub local_size: u64,
    pub base_content: String,
    pub base_metadata: String,
    pub choice: Option<ConflictChoice>,
    pub resolved: Option<Item>,
    pub error: String,
}

#[derive(Debug, Serialize)]
pub struct ConflictInfo {
    pub drive_id: String,
    pub item_id: String,
    pub conflict_id: String,
    pub path: String,
    pub local_size: u64,
    pub remote_size: i64,
    pub remote_modified: String,
    pub waiting_for_system: bool,
    pub error: String,
}

impl Operation {
    pub(crate) fn compensating(&self) -> bool {
        matches!(self, Self::Modify { name, parent, contents, .. }
            if usize::from(name.is_some()) + usize::from(parent.is_some()) + usize::from(contents.is_some()) > 1)
    }
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub(crate) enum MutationStep {
    Rename { name: String },
    Move { parent: String },
    Upload,
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub(crate) enum MutationPhase {
    Applying,
    RollingBack,
    RolledBack,
    Committed,
    Failed,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub(crate) struct MutationRecord {
    pub key: String,
    pub base_content: String,
    pub base_metadata: String,
    pub original: Item,
    pub expected: Item,
    pub undo: Vec<MutationStep>,
    pub pending: Option<MutationStep>,
    pub phase: MutationPhase,
    pub error: Option<String>,
}

#[derive(Debug, Serialize)]
pub struct ProviderError {
    pub code: String,
    pub message: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub item: Option<Item>,
}

impl ProviderError {
    pub fn new(code: &str, message: impl Into<String>) -> Self {
        Self {
            code: code.into(),
            message: message.into(),
            item: None,
        }
    }

    pub fn with_item(mut self, item: Item) -> Self {
        self.item = Some(item);
        self
    }

    pub fn from_error(error: &anyhow::Error) -> Self {
        use cloudreve_api::error::ApiError;
        if let Some(error) = error.downcast_ref::<Self>() {
            return Self {
                code: error.code.clone(),
                message: error.message.clone(),
                item: error.item.clone(),
            };
        }
        let code = match error.downcast_ref::<ApiError>() {
            Some(
                ApiError::LoginRequired(_)
                | ApiError::RefreshTokenExpired
                | ApiError::NoTokensAvailable
                | ApiError::InvalidToken(_),
            ) => "not_authenticated",
            Some(ApiError::ApiError {
                code: 404 | 40016, ..
            }) => "no_such_item",
            Some(ApiError::ApiError { code: 40076, .. }) => "conflict",
            Some(ApiError::ApiError { code: 40049, .. }) => "unsupported",
            Some(ApiError::ApiError { code: 403, .. }) => "permission",
            Some(ApiError::RequestError(_)) => "server_unreachable",
            _ => "transient",
        };
        Self::new(code, format!("{error:#}"))
    }
}

impl std::fmt::Display for ProviderError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.message.fmt(f)
    }
}
impl std::error::Error for ProviderError {}

pub fn validate_name(name: &str) -> anyhow::Result<()> {
    if name.is_empty() || name == "." || name == ".." || name.contains(['/', '\0']) {
        return Err(ProviderError::new("unsupported", "Invalid filename").into());
    }
    Ok(())
}
