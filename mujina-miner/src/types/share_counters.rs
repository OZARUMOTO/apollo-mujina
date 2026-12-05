//! Per-thread share counters.
//!
//! The scheduler measures per-thread hashrate for its own bookkeeping, but
//! board telemetry is produced by the board, which has no view of the
//! scheduler. A hash thread records every share it finds here, so its board
//! can publish a per-stick hashrate and best share.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use super::{HashRate, HashrateEstimator, Work};

/// Window the per-stick hashrate is averaged over, matching the
/// scheduler's own estimator.
const WINDOW: Duration = Duration::from_secs(5 * 60);

/// Share counters for one hash thread, shared with the board that owns it.
pub struct ShareCounters {
    inner: Mutex<Inner>,
}

struct Inner {
    estimator: HashrateEstimator,
    best_share: f64,
}

impl ShareCounters {
    /// Creates counters for a single thread.
    pub fn new() -> Arc<Self> {
        Arc::new(Self {
            inner: Mutex::new(Inner {
                estimator: HashrateEstimator::new(WINDOW),
                best_share: 0.0,
            }),
        })
    }

    /// Records a found share: its work feeds the hashrate window and its
    /// difficulty is weighed against the thread's best.
    pub fn record(&self, work: Work, difficulty: f64) {
        let Ok(mut inner) = self.inner.lock() else {
            // Poisoned means another thread panicked mid-record; the
            // counters are still readable, so keep hashing.
            return;
        };
        inner.estimator.record(work);
        if difficulty > inner.best_share {
            inner.best_share = difficulty;
        }
    }

    /// Hashrate over the window, in hashes per second.
    pub fn hashrate(&self) -> HashRate {
        match self.inner.lock() {
            Ok(mut inner) => inner.estimator.hashrate(),
            Err(_) => HashRate::from(0u64),
        }
    }

    /// Hardest share this thread has found.
    pub fn best_share(&self) -> f64 {
        match self.inner.lock() {
            Ok(inner) => inner.best_share,
            Err(_) => 0.0,
        }
    }
}

impl Default for ShareCounters {
    fn default() -> Self {
        Self {
            inner: Mutex::new(Inner {
                estimator: HashrateEstimator::new(WINDOW),
                best_share: 0.0,
            }),
        }
    }
}
