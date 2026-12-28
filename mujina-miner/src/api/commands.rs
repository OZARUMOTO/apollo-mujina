//! Command types sent from API handlers to backend components.
//!
//! Each command carries a oneshot reply channel so the handler can
//! await the result and translate it into an HTTP response.

use anyhow::Result;
use tokio::sync::oneshot;

/// Commands from the API to the scheduler.
pub enum SchedulerCommand {
    /// Pause job distribution to all threads.
    PauseMining { reply: oneshot::Sender<Result<()>> },

    /// Resume job distribution after a pause.
    ResumeMining { reply: oneshot::Sender<Result<()>> },

    /// Update the active source's display name and pool URL after a pool
    /// settings change. No reply is needed.
    SetSourceInfo { name: String, url: Option<String> },
}

/// Commands from the API to board management.
pub enum BoardCommand {
    /// Set a fan's target duty cycle on a specific board.
    SetFanTarget {
        board: String,
        fan: String,
        /// Target duty cycle (0--100), or None for automatic control.
        percent: Option<u8>,
        reply: oneshot::Sender<Result<()>>,
    },
}
