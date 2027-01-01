//! Speed limits: token buckets shared by connections (MIGRATION_PLAN §4.3.9).
//! One global bucket covers every download, and each download has its own.
//! XDM slept per segment; a shared bucket keeps the total under the limit
//! whatever the number of connections.

use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use tokio::sync::Notify;
use tokio::time::Instant;

/// Smallest burst, so tiny limits still move whole network reads.
const MIN_BURST: f64 = 16.0 * 1024.0;
/// Largest write batch per connection.
pub(crate) const MAX_BATCH: usize = 256 * 1024;

#[derive(Debug)]
struct Bucket {
    tokens: f64,
    last: Instant,
    /// Every token added since the start: a waiter may go once this reaches
    /// the point where its debt is paid, whatever the rate did meanwhile.
    credited: f64,
}

impl Bucket {
    /// Add the tokens earned since `last` at `rate`.
    fn refill(&mut self, rate: u64, now: Instant) {
        let earned = now.duration_since(self.last).as_secs_f64() * rate as f64;
        self.credited += earned;
        self.tokens = (self.tokens + earned).min(burst(rate));
        self.last = now;
    }
}

/// A token bucket in bytes per second; 0 means no limit.
#[derive(Debug)]
pub(crate) struct Limiter {
    /// Written only under the bucket's lock.
    rate: AtomicU64,
    bucket: Mutex<Bucket>,
    /// Wakes waiters when the rate changes, so they wait at the new one.
    changed: Notify,
}

impl Limiter {
    pub(crate) fn new(bytes_per_sec: u64) -> Self {
        Self {
            rate: AtomicU64::new(bytes_per_sec),
            bucket: Mutex::new(Bucket {
                tokens: burst(bytes_per_sec),
                last: Instant::now(),
                credited: 0.0,
            }),
            changed: Notify::new(),
        }
    }

    fn bucket(&self) -> std::sync::MutexGuard<'_, Bucket> {
        self.bucket
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// The limit in bytes per second; 0 means none.
    pub(crate) fn rate(&self) -> u64 {
        self.rate.load(Ordering::Relaxed)
    }

    /// Change the limit. Connections waiting at the old rate recompute their
    /// wait at once; without a limit they go, and the debt is dropped.
    pub(crate) fn set_rate(&self, bytes_per_sec: u64) {
        {
            let mut b = self.bucket();
            // The time so far was earned at the old rate.
            b.refill(self.rate(), Instant::now());
            if bytes_per_sec == 0 {
                b.tokens = b.tokens.max(0.0);
            }
            self.rate.store(bytes_per_sec, Ordering::Relaxed);
        }
        self.changed.notify_waiters();
    }

    /// How many bytes a connection should batch per write: smaller when
    /// limited, so eight connections share a small limit smoothly.
    pub(crate) fn batch(&self) -> usize {
        match self.rate() {
            0 => MAX_BATCH,
            rate => usize::try_from(rate / 8)
                .unwrap_or(MAX_BATCH)
                .clamp(4 * 1024, MAX_BATCH),
        }
    }

    /// Wait until `n` bytes may pass. The bucket may go into debt (a batch
    /// larger than the burst never deadlocks); the debt is paid by waiting.
    pub(crate) async fn acquire(&self, n: usize) {
        let paid_at = {
            let mut b = self.bucket();
            let rate = self.rate();
            let now = Instant::now();
            if rate == 0 {
                b.last = now;
                return;
            }
            b.refill(rate, now);
            b.tokens -= n as f64;
            if b.tokens >= 0.0 {
                return;
            }
            b.credited - b.tokens
        };
        loop {
            // Registered before the rate is read, so a change can't slip by.
            let changed = self.changed.notified();
            tokio::pin!(changed);
            changed.as_mut().enable();
            let wait = {
                let mut b = self.bucket();
                let rate = self.rate();
                if rate == 0 {
                    return;
                }
                b.refill(rate, Instant::now());
                let owed = paid_at - b.credited;
                if owed <= 0.0 {
                    return;
                }
                Duration::from_secs_f64(owed / rate as f64)
            };
            tokio::select! {
                () = tokio::time::sleep(wait) => {}
                () = changed => {}
            }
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

    /// 8 KiB/s with a 256 KiB batch queued: about 30 s to wait at that rate.
    async fn waiting_at_8_kib(l: &std::sync::Arc<Limiter>) -> tokio::task::JoinHandle<Duration> {
        l.set_rate(8 * 1024);
        let waiter = std::sync::Arc::clone(l);
        let task = tokio::spawn(async move { time_to_pass(&waiter, 256 * KIB, 256 * KIB).await });
        tokio::time::sleep(Duration::from_millis(100)).await;
        task
    }

    #[tokio::test(start_paused = true)]
    async fn clearing_the_limit_releases_a_waiting_batch() {
        let l = std::sync::Arc::new(Limiter::new(0));
        let task = waiting_at_8_kib(&l).await;

        l.set_rate(0);

        assert!(task.await.unwrap() < Duration::from_secs(1));
    }

    #[tokio::test(start_paused = true)]
    async fn raising_the_limit_shortens_the_wait() {
        let l = std::sync::Arc::new(Limiter::new(0));
        let task = waiting_at_8_kib(&l).await;

        // 240 KiB still owed, now at 1 MiB/s: about a quarter second.
        l.set_rate(1024 * 1024);

        assert!(task.await.unwrap() < Duration::from_secs(1));
    }

    /// Only clearing the limit forgives the debt: after a raise, the next
    /// batch still waits for the queued one.
    #[tokio::test(start_paused = true)]
    async fn raising_the_limit_keeps_the_debt_owed() {
        let l = std::sync::Arc::new(Limiter::new(0));
        let _task = waiting_at_8_kib(&l).await;

        // About 240 KiB owed, now at 16 KiB/s: about 15 s.
        l.set_rate(16 * 1024);

        assert!(time_to_pass(&l, KIB, KIB).await > Duration::from_secs(10));
    }

    /// Idle time before a raise was earned at the old rate: it fills only the
    /// old, small bucket, so a batch of one second at the new rate still waits.
    #[rstest::rstest]
    #[case::long_idle(10, 1024)]
    #[case::short_idle(5, 512)]
    #[tokio::test(start_paused = true)]
    async fn idle_time_before_a_raise_is_earned_at_the_old_rate(
        #[case] idle_secs: u64,
        #[case] new_kib: usize,
    ) {
        let l = Limiter::new(8 * 1024);
        tokio::time::sleep(Duration::from_secs(idle_secs)).await;

        l.set_rate(new_kib as u64 * 1024);

        let took = time_to_pass(&l, new_kib * KIB, new_kib * KIB).await;
        assert!(took > Duration::from_millis(900), "{took:?}");
    }

    #[tokio::test(start_paused = true)]
    async fn debt_is_dropped_with_the_limit() {
        let l = std::sync::Arc::new(Limiter::new(0));
        let task = waiting_at_8_kib(&l).await;
        l.set_rate(0);
        task.await.unwrap();

        l.set_rate(8 * 1024);

        // The old debt would mean about 30 s for this.
        assert!(time_to_pass(&l, KIB, KIB).await < Duration::from_secs(1));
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
