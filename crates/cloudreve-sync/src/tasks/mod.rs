#[cfg(windows)]
mod download;
#[cfg(windows)]
mod queue;
mod types;
#[cfg(windows)]
mod upload;

#[cfg(windows)]
pub use queue::{TaskAlreadyQueued, TaskQueue, TaskQueueConfig};
pub use types::{TaskKind, TaskPayload, TaskProgress};
