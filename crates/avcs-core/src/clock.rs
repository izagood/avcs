//! Lamport clock: the deterministic tie-break for concurrent operations.

/// A monotonic Lamport clock for one actor or process.
#[derive(Debug, Clone, Default)]
pub struct LamportClock(i64);

impl LamportClock {
    /// Start at `start`; the first [`tick`](Self::tick) returns `start + 1`.
    pub fn new(start: i64) -> Self {
        Self(start)
    }
    /// Local event: advance and return.
    pub fn tick(&mut self) -> i64 {
        self.0 = self.0.saturating_add(1);
        self.0
    }
    /// Receive a remote stamp: merge, then advance.
    pub fn observe(&mut self, remote: i64) -> i64 {
        self.0 = self.0.max(remote);
        self.tick()
    }
    /// The current time, without advancing.
    pub fn value(&self) -> i64 {
        self.0
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn observe_merges_then_advances() {
        let mut c = LamportClock::new(3);
        assert_eq!(c.tick(), 4);
        assert_eq!(c.observe(10), 11);
        assert_eq!(c.observe(2), 12);
        assert_eq!(c.value(), 12);
    }
}
