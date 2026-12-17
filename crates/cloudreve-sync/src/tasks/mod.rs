#[cfg(windows)]
mod download;
#[cfg(windows)]
mod queue;
mod types;
#[cfg(windows)]
mod upload;

#[cfg(windows)]
pub(crate) use download::remove_leftover_downloads;
#[cfg(windows)]
pub use queue::{TaskQueue, TaskQueueConfig};
pub use types::{TaskKind, TaskPayload, TaskProgress};
