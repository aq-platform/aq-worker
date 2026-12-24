//! Output-only recovery. A refusal never changes pending bytes or authority.
use std::time::Duration;
use tokio::time::Instant;

pub(super) const WINDOW: Duration = Duration::from_secs(60);
pub(super) const REFUSAL: &str = "observation_refusal: upload recovery window exhausted";
pub(super) struct Recovery {
    window: Duration,
    deadline: Option<Instant>,
    failures: u32,
}
impl Recovery {
    pub(super) fn new(window: Duration) -> Self {
        Self {
            window,
            deadline: None,
            failures: 0,
        }
    }
    pub(super) fn deadline(&self) -> Instant {
        self.deadline
            .unwrap_or_else(|| Instant::now() + self.window)
    }
    pub(super) fn succeeded(&mut self) {
        self.deadline = None;
        self.failures = 0;
    }
    pub(super) fn failed(&mut self) {
        self.deadline
            .get_or_insert_with(|| Instant::now() + self.window);
        self.failures = self.failures.saturating_add(1);
    }
    pub(super) fn expired(&self) -> bool {
        self.deadline.is_some_and(|at| Instant::now() >= at)
    }
    pub(super) fn delay(&self) -> Duration {
        if self.failures == 0 {
            return Duration::from_millis(50);
        }
        let base = 250_u64 * (1 << self.failures.saturating_sub(1).min(4));
        let delay = Duration::from_millis(base + u64::from(rand::random::<u8>()));
        delay.min(self.deadline().saturating_duration_since(Instant::now()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[tokio::test(start_paused = true)]
    async fn exponential_jitter_is_capped_and_window_does_not_slide() {
        let mut recovery = Recovery::new(WINDOW);
        for base in [250, 500, 1000, 2000, 4000, 4000] {
            recovery.failed();
            let delay = recovery.delay();
            assert!(
                (Duration::from_millis(base)..=Duration::from_millis(base + 255)).contains(&delay)
            );
        }
        tokio::time::advance(WINDOW).await;
        assert!(recovery.expired());
        recovery.succeeded();
        assert!(!recovery.expired());
        assert_eq!(recovery.delay(), Duration::from_millis(50));
    }
}
