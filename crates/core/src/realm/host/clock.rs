//! The host's one clock. The lock machine reads no clock: the shell hands
//! it this one's time with every event.

use std::time::{Duration, Instant, SystemTime};

/// Milliseconds since hosting began, on both clocks.
pub(super) struct Clock {
    steady: Instant,
    wall: SystemTime,
}

impl Clock {
    pub(super) fn start() -> Self {
        Self {
            steady: Instant::now(),
            wall: SystemTime::now(),
        }
    }

    /// Now: the larger of the steady and the wall clock since the start, so
    /// time asleep counts even where the steady clock stops.
    pub(super) fn now(&self) -> u64 {
        let steady = self.steady.elapsed();
        let wall = SystemTime::now()
            .duration_since(self.wall)
            .unwrap_or_default();
        u64::try_from(steady.max(wall).as_millis()).unwrap_or(u64::MAX)
    }

    /// A time on this clock as a steady instant, for traces.
    pub(super) fn instant(&self, at: u64) -> Instant {
        self.steady + Duration::from_millis(at)
    }
}
