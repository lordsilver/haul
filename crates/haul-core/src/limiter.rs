//! One token bucket shared by every transfer, so a single speed cap covers all
//! parallel streams.

use std::{
    sync::{
        Mutex,
        atomic::{AtomicU64, Ordering},
    },
    time::Duration,
};

use tokio::{sync::Notify, time::Instant};

pub(crate) struct Limiter {
    /// Cached `rate.to_bits()` for an uncontended atomic fast-path when no
    /// speed cap is active (`rate <= 0.0`).
    rate_bits: AtomicU64,
    state: Mutex<Bucket>,
    /// Wakes every throttled transfer immediately when the cap changes.
    changed: Notify,
}

struct Bucket {
    /// Bytes per second; 0 is no cap.
    rate: f64,
    /// When the bucket is next free.
    free_at: Instant,
    /// Counts the changes of the cap.
    changes: u64,
}

impl Limiter {
    pub fn new(rate: f64) -> Self {
        let rate = rate.max(0.0);
        Self {
            rate_bits: AtomicU64::new(rate.to_bits()),
            state: Mutex::new(Bucket {
                rate,
                free_at: Instant::now(),
                changes: 0,
            }),
            changed: Notify::new(),
        }
    }

    pub fn rate(&self) -> f64 {
        f64::from_bits(self.rate_bits.load(Ordering::Acquire))
    }

    pub fn set_rate(&self, rate: f64) {
        let rate = rate.max(0.0);
        {
            let mut b = crate::lock::held(&self.state);
            b.rate = rate;
            b.free_at = Instant::now();
            b.changes += 1;
            self.rate_bits.store(rate.to_bits(), Ordering::Release);
        }
        self.changed.notify_waiters();
    }

    /// Waits until `n` more bytes fit under the cap. A wait the cap changes
    /// during ends immediately: the next bytes are counted under the new cap.
    pub async fn throttle(&self, n: usize) {
        if f64::from_bits(self.rate_bits.load(Ordering::Relaxed)) <= 0.0 {
            return;
        }
        let (until, changes) = {
            let mut b = crate::lock::held(&self.state);
            if b.rate <= 0.0 {
                return;
            }
            let now = Instant::now();
            let raw = n as f64 / b.rate;
            let wait = if raw.is_finite() {
                raw.clamp(0.0, 60.0)
            } else {
                60.0
            };
            let base = b.free_at.max(now);
            b.free_at = base
                .checked_add(Duration::from_secs_f64(wait))
                .unwrap_or(base);
            (b.free_at, b.changes)
        };
        if until.saturating_duration_since(Instant::now()) <= Duration::from_millis(50) {
            return;
        }
        let notified = self.changed.notified();
        tokio::pin!(notified);
        // Enable the waiter before checking `changes` so a concurrent
        // `set_rate` cannot slip between reading `changes` and awaiting.
        notified.as_mut().enable();
        if crate::lock::held(&self.state).changes != changes {
            return;
        }
        tokio::select! {
            biased;
            _ = notified => {}
            _ = tokio::time::sleep_until(until) => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A cap lifted while a transfer waits under it lets the transfer go at
    /// once, not when the old cap would have.
    #[tokio::test(start_paused = true)]
    async fn a_lifted_cap_lets_go_at_once() {
        let limiter = std::sync::Arc::new(Limiter::new(100.0));
        let waiting = tokio::spawn({
            let limiter = limiter.clone();
            async move { limiter.throttle(10_000).await }
        });
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert!(!waiting.is_finished(), "held under the cap");
        limiter.set_rate(0.0);
        tokio::task::yield_now().await;
        assert!(waiting.is_finished(), "let go at once");
    }

    #[tokio::test(start_paused = true)]
    async fn tiny_positive_rate_does_not_panic() {
        let limiter = Limiter::new(1e-310);
        // Must clamp instead of panicking in Duration::from_secs_f64.
        tokio::time::timeout(Duration::from_millis(10), limiter.throttle(16_384))
            .await
            .ok();
    }
}
