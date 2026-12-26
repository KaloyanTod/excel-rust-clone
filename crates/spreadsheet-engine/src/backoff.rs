//! Exponential retry delay for storage failures.

use std::time::{Duration, Instant};

/// Doubles the delay after each consecutive failure, up to a cap.
#[derive(Debug, Clone)]
pub(crate) struct Backoff {
    initial: Duration,
    max: Duration,
    failures: u32,
    retry_at: Option<Instant>,
}

impl Backoff {
    /// No failure yet; the first one waits for `initial`.
    pub(crate) const fn new(initial: Duration, max: Duration) -> Self {
        Self {
            initial,
            max,
            failures: 0,
            retry_at: None,
        }
    }

    /// Records a failure at `now` and returns the delay before the next attempt.
    pub(crate) fn fail(&mut self, now: Instant) -> Duration {
        let factor = 1_u32 << self.failures.min(16);
        let delay = self.initial.saturating_mul(factor).min(self.max);
        self.failures = self.failures.saturating_add(1);
        self.retry_at = Some(now + delay);
        delay
    }

    /// Clears the failure streak after a success.
    pub(crate) fn reset(&mut self) {
        self.failures = 0;
        self.retry_at = None;
    }

    /// Returns when the next attempt is allowed, if a failure is pending.
    pub(crate) const fn retry_at(&self) -> Option<Instant> {
        self.retry_at
    }

    /// Returns whether attempts must still wait at `now`.
    pub(crate) fn is_waiting(&self, now: Instant) -> bool {
        self.retry_at.is_some_and(|at| now < at)
    }
}

#[cfg(test)]
mod tests {
    use std::time::{Duration, Instant};

    use super::Backoff;

    #[test]
    fn delays_double_up_to_the_cap_and_reset_on_success() {
        let now = Instant::now();
        let mut backoff = Backoff::new(Duration::from_millis(100), Duration::from_millis(350));
        assert!(!backoff.is_waiting(now));
        assert_eq!(backoff.fail(now), Duration::from_millis(100));
        assert_eq!(backoff.fail(now), Duration::from_millis(200));
        assert_eq!(backoff.fail(now), Duration::from_millis(350));
        assert!(backoff.is_waiting(now));
        assert!(!backoff.is_waiting(now + Duration::from_millis(350)));
        backoff.reset();
        assert_eq!(backoff.retry_at(), None);
        assert_eq!(backoff.fail(now), Duration::from_millis(100));
    }
}
