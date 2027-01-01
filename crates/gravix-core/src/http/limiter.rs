//! Speed limits: token buckets shared by connections (MIGRATION_PLAN §4.3.9).
//! One global bucket covers every download, and each download has its own.
//! XDM slept per segment; a shared bucket keeps the total under the limit
//! whatever the number of connections.

use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use tokio::time::Instant;

/// Smallest burst, so tiny limits still move whole network reads.
const MIN_BURST: f64 = 16.0 * 1024.0;
/// Largest write batch per connection.
pub(crate) const MAX_BATCH: usize = 256 * 1024;

#[derive(Debug)]
struct Bucket {
    tokens: f64,
    last: Instant,
}

/// A token bucket in bytes per second; 0 means no limit.
#[derive(Debug)]
pub(crate) struct Limiter {
    rate: AtomicU64,
    bucket: Mutex<Bucket>,
}

impl Limiter {
    pub(crate) fn new(bytes_per_sec: u64) -> Self {
        Self {
            rate: AtomicU64::new(bytes_per_sec),
            bucket: Mutex::new(Bucket {
                tokens: burst(bytes_per_sec),
                last: Instant::now(),
            }),
        }
    }

    /// The limit in bytes per second; 0 means none.
    pub(crate) fn rate(&self) -> u64 {
        self.rate.load(Ordering::Relaxed)
    }

    /// Change the limit; running downloads follow at once.
    pub(crate) fn set_rate(&self, bytes_per_sec: u64) {
        self.rate.store(bytes_per_sec, Ordering::Relaxed);
    }

    /// How many bytes a connection should batch per write: smaller when
    /// limited, so eight connections share a small limit smoothly.
    pub(crate) fn batch(&self) -> usize {
        match self.rate.load(Ordering::Relaxed) {
            0 => MAX_BATCH,
            rate => usize::try_from(rate / 8)
                .unwrap_or(MAX_BATCH)
                .clamp(4 * 1024, MAX_BATCH),
        }
    }

    /// Wait until `n` bytes may pass. The bucket may go into debt (a batch
    /// larger than the burst never deadlocks); the debt is paid by waiting.
    pub(crate) async fn acquire(&self, n: usize) {
        let wait = {
            let rate = self.rate.load(Ordering::Relaxed);
            let mut b = self
                .bucket
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let now = Instant::now();
            if rate == 0 {
                b.last = now;
                return;
            }
            let rate_f = rate as f64;
            let elapsed = now.duration_since(b.last).as_secs_f64();
            b.tokens = (b.tokens + elapsed * rate_f).min(burst(rate));
            b.last = now;
            b.tokens -= n as f64;
            if b.tokens >= 0.0 {
                Duration::ZERO
            } else {
                Duration::from_secs_f64(-b.tokens / rate_f)
            }
        };
        if !wait.is_zero() {
            tokio::time::sleep(wait).await;
        }
    }
}

/// One second of rate, at least [`MIN_BURST`].
fn burst(rate: u64) -> f64 {
    (rate as f64).max(MIN_BURST)
}

#[cfg(test)]
mod tests {
    use super::*;

    const KIB: usize = 1024;

    async fn time_to_pass(limiter: &Limiter, total: usize, step: usize) -> Duration {
        let start = Instant::now();
        let mut sent = 0;
        while sent < total {
            limiter.acquire(step).await;
            sent += step;
        }
        start.elapsed()
    }

    #[tokio::test(start_paused = true)]
    async fn unlimited_never_waits() {
        let l = Limiter::new(0);
        assert_eq!(time_to_pass(&l, 10 * 1024 * KIB, 64 * KIB).await, Duration::ZERO);
    }

    #[tokio::test(start_paused = true)]
    async fn limit_holds_the_average_rate() {
        // 100 KiB/s, a full 100 KiB bucket, 500 KiB to send: about 4 s.
        let l = Limiter::new(100 * 1024);
        let took = time_to_pass(&l, 500 * KIB, 16 * KIB).await;
        assert!((3.8..=4.3).contains(&took.as_secs_f64()), "{took:?}");
    }

    #[tokio::test(start_paused = true)]
    async fn batch_larger_than_the_burst_does_not_deadlock() {
        let l = Limiter::new(1024);
        let took = time_to_pass(&l, 64 * KIB, 64 * KIB).await;
        assert!(took.as_secs_f64() < 60.0, "{took:?}");
    }

    #[tokio::test(start_paused = true)]
    async fn rate_change_applies_at_once() {
        let l = Limiter::new(1024);
        l.set_rate(0);
        assert_eq!(time_to_pass(&l, 1024 * KIB, 64 * KIB).await, Duration::ZERO);
    }

    #[test]
    fn batch_shrinks_under_a_small_limit() {
        assert_eq!(Limiter::new(64 * 1024).batch(), 8 * KIB);
    }

    #[test]
    fn batch_is_full_without_a_limit() {
        assert_eq!(Limiter::new(0).batch(), MAX_BATCH);
    }

    #[test]
    fn batch_has_a_floor() {
        assert_eq!(Limiter::new(1).batch(), 4 * KIB);
    }
}
