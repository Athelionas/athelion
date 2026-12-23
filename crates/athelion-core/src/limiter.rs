//! A token-bucket rate limiter shared by all connections of a session.

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// Longest a single transfer is delayed, so that a lowered limit cannot
/// freeze a connection for long.
const MAX_DELAY: Duration = Duration::from_secs(20);

/// Rate limits that several torrents share, on top of their own and of
/// the session's: give the same group to each of them with
/// [`Options::group`](crate::torrent::Options::group) or
/// [`Torrent::set_rate_group`](crate::torrent::Torrent::set_rate_group).
/// A clone is the same group.
#[derive(Clone)]
pub struct RateGroup(Arc<(RateLimiter, RateLimiter)>);

impl RateGroup {
    /// A group with limits in bytes per second for the payload data its
    /// torrents receive and send together; zero means unlimited.
    pub fn new(down: u64, up: u64) -> Self {
        RateGroup(Arc::new((RateLimiter::new(down), RateLimiter::new(up))))
    }

    /// Changes the limits, for all torrents of the group at once.
    pub fn set_limits(&self, down: u64, up: u64) {
        self.0.0.set(down);
        self.0.1.set(up);
    }

    /// The current limits as `(down, up)`.
    pub fn limits(&self) -> (u64, u64) {
        (self.0.0.rate(), self.0.1.rate())
    }

    pub(crate) fn down(&self) -> &RateLimiter {
        &self.0.0
    }

    pub(crate) fn up(&self) -> &RateLimiter {
        &self.0.1
    }
}

impl std::fmt::Debug for RateGroup {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let (down, up) = self.limits();
        f.debug_struct("RateGroup").field("down", &down).field("up", &up).finish()
    }
}

pub(crate) struct RateLimiter {
    /// Bytes per second; zero means unlimited.
    rate: AtomicU64,
    bucket: Mutex<Bucket>,
}

struct Bucket {
    /// Bytes that may pass now. Negative while transfers are being paid off.
    tokens: f64,
    filled: Instant,
}

impl RateLimiter {
    pub(crate) fn new(rate: u64) -> Self {
        RateLimiter { rate: AtomicU64::new(rate), bucket: Mutex::new(Bucket { tokens: rate as f64, filled: Instant::now() }) }
    }

    pub(crate) fn set(&self, rate: u64) {
        self.rate.store(rate, Ordering::Relaxed);
    }

    pub(crate) fn rate(&self) -> u64 {
        self.rate.load(Ordering::Relaxed)
    }

    /// Accounts for `amount` bytes and waits as long as the limit requires.
    /// Callers queue up behind each other, so the limit holds in total.
    pub(crate) async fn acquire(&self, amount: u64) {
        let rate = self.rate() as f64;
        if rate == 0.0 {
            return;
        }
        let delay = {
            let mut bucket = self.bucket.lock().expect("bucket lock");
            let now = Instant::now();
            // At most one second's worth may be saved up for a burst.
            bucket.tokens = (bucket.tokens + now.duration_since(bucket.filled).as_secs_f64() * rate).min(rate);
            bucket.filled = now;
            bucket.tokens -= amount as f64;
            if bucket.tokens >= 0.0 {
                return;
            }
            Duration::from_secs_f64(-bucket.tokens / rate).min(MAX_DELAY)
        };
        tokio::time::sleep(delay).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Each connection waits out one block before it asks for the next,
    /// so those waiting take turns: none gets ahead by having come
    /// first or by having more to send.
    #[tokio::test(flavor = "multi_thread")]
    async fn those_waiting_take_turns() {
        use std::sync::Arc;
        let limiter = Arc::new(RateLimiter::new(200_000));
        limiter.acquire(200_000).await; // nothing saved up
        let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let mut tasks = Vec::new();
        for late in [0u64, 0, 150, 300] {
            let (limiter, stop) = (limiter.clone(), stop.clone());
            tasks.push(tokio::spawn(async move {
                tokio::time::sleep(Duration::from_millis(late)).await;
                let since = Instant::now();
                let mut blocks = 0u32;
                while !stop.load(Ordering::Relaxed) {
                    limiter.acquire(4_000).await;
                    blocks += 1;
                }
                f64::from(blocks) / since.elapsed().as_secs_f64()
            }));
        }
        tokio::time::sleep(Duration::from_millis(2300)).await;
        stop.store(true, Ordering::Relaxed);
        let mut rates = Vec::new();
        for task in tasks {
            rates.push(task.await.unwrap());
        }
        // 50 blocks a second in all. The share of each depends on how
        // many were waiting while it ran, never on who came first.
        let (least, most) = (rates.iter().cloned().fold(f64::MAX, f64::min), rates.iter().cloned().fold(0.0, f64::max));
        assert!(most / least < 1.5, "{rates:?}");
        assert!(rates.iter().all(|rate| *rate > 9.0 && *rate < 26.0), "{rates:?}");
    }

    #[tokio::test]
    async fn delays_transfers_beyond_the_rate() {
        let limiter = RateLimiter::new(10_000);
        let start = Instant::now();
        limiter.acquire(10_000).await;
        assert!(start.elapsed() < Duration::from_millis(100), "the first second's worth passes at once");
        limiter.acquire(2_000).await;
        limiter.acquire(1_000).await;
        let elapsed = start.elapsed();
        assert!(elapsed > Duration::from_millis(250) && elapsed < Duration::from_millis(900), "{elapsed:?}");

        limiter.set(0);
        let start = Instant::now();
        limiter.acquire(u64::MAX / 2).await;
        assert!(start.elapsed() < Duration::from_millis(100), "unlimited");
    }
}
