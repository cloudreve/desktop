use serde::{Deserialize, Serialize};
use std::{collections::HashMap, path::PathBuf};

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct DriveConfig {
    pub id: String,
    pub name: String,
    pub instance_url: String,
    pub remote_path: String,
    pub credentials: Credentials,
    pub sync_path: PathBuf,
    pub icon_path: Option<String>,
    pub raw_icon_path: Option<String>,
    pub enabled: bool,
    pub user_id: String,
    #[cfg(windows)]
    pub sync_root_id: Option<crate::cfapi::root::SyncRootId>,
    #[cfg(not(windows))]
    pub sync_root_id: Option<String>,
    #[serde(default)]
    pub ignore_patterns: Vec<String>,
    #[serde(flatten)]
    pub extra: HashMap<String, serde_json::Value>,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct Credentials {
    pub access_token: Option<String>,
    pub refresh_token: String,
    pub refresh_expires: String,
    pub access_expires: Option<String>,
}
