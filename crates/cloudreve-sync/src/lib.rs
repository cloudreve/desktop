#[cfg(windows)]
pub mod cfapi;
pub mod config;
pub mod drive;
pub mod events;
pub mod inventory;
pub mod logging;
#[cfg(windows)]
pub mod shellext;
pub mod tasks;
pub mod uploader;
#[cfg(windows)]
pub mod utils;

// Re-export commonly used types
pub use config::{AppConfig, ConfigManager};
#[cfg(windows)]
pub use drive::manager::DriveManager;
pub use drive::config::{Credentials, DriveConfig};
pub use drive::types::{DriveInfo, DriveInfoStatus, StatusSummary, TaskWithProgress};
pub use events::{Event, EventBroadcaster};
pub use logging::{LogConfig, LogGuard};

/// User agent string for HTTP requests
pub const USER_AGENT: &str = concat!("cloudreve-desktop/", env!("CARGO_PKG_VERSION"));

#[macro_use]
extern crate rust_i18n;

i18n!("../../locales");

/// Initialize the application root path (Windows Package detection)
pub fn init_app_root() {
    #[cfg(windows)]
    utils::app::init_app_root();
}
