use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Instant;

/// Shared token-bucket rate limiter covering both native HTTP segments and external tool local relay.
/// Uses an atomic fast-path when unlimited (`rate_bytes_per_sec == 0`) so hot chunk loops take zero locks.
#[derive(Debug, Clone)]
pub struct SharedRateLimiter {
    fast_rate_bps: Arc<AtomicU64>,
    fast_consumed_bytes: Arc<AtomicU64>,
    inner: Arc<Mutex<RateLimiterState>>,
}

#[derive(Debug)]
struct RateLimiterState {
    rate_bytes_per_sec: u64,
    burst_capacity: u64,
    available_tokens: f64,
    last_refill: Instant,
}

impl SharedRateLimiter {
    pub fn new(rate_bytes_per_sec: u64) -> Self {
        let burst = if rate_bytes_per_sec == 0 {
            0
        } else {
            (rate_bytes_per_sec / 2).max(16_384)
        };
        Self {
            fast_rate_bps: Arc::new(AtomicU64::new(rate_bytes_per_sec)),
            fast_consumed_bytes: Arc::new(AtomicU64::new(0)),
            inner: Arc::new(Mutex::new(RateLimiterState {
                rate_bytes_per_sec,
                burst_capacity: burst,
                available_tokens: burst as f64,
                last_refill: Instant::now(),
            })),
        }
    }

    pub fn set_rate(&self, rate_bytes_per_sec: u64) {
        let mut guard = self.inner.lock().unwrap();
        guard.rate_bytes_per_sec = rate_bytes_per_sec;
        guard.burst_capacity = if rate_bytes_per_sec == 0 {
            0
        } else {
            (rate_bytes_per_sec / 2).max(16_384)
        };
        guard.available_tokens = guard.burst_capacity as f64;
        guard.last_refill = Instant::now();
        self.fast_rate_bps
            .store(rate_bytes_per_sec, Ordering::Release);
    }

    /// Attempts to consume up to `requested` bytes, returning `(granted_bytes, wait_ms_if_zero)`.
    #[inline]
    pub fn acquire(&self, requested: usize) -> (usize, u64) {
        if self.fast_rate_bps.load(Ordering::Acquire) == 0 {
            self.fast_consumed_bytes
                .fetch_add(requested as u64, Ordering::Relaxed);
            return (requested, 0);
        }
        let mut guard = self.inner.lock().unwrap();
        if guard.rate_bytes_per_sec == 0 {
            self.fast_consumed_bytes
                .fetch_add(requested as u64, Ordering::Relaxed);
            return (requested, 0);
        }
        let now = Instant::now();
        let elapsed = now.duration_since(guard.last_refill).as_secs_f64();
        guard.last_refill = now;
        guard.available_tokens = (guard.available_tokens
            + elapsed * (guard.rate_bytes_per_sec as f64))
            .min(guard.burst_capacity as f64);

        if guard.available_tokens >= 1.0 {
            let grant = (requested as f64).min(guard.available_tokens) as usize;
            guard.available_tokens -= grant as f64;
            self.fast_consumed_bytes
                .fetch_add(grant as u64, Ordering::Relaxed);
            (grant, 0)
        } else {
            let deficit = 1.0 - guard.available_tokens;
            let wait_ms = ((deficit / (guard.rate_bytes_per_sec as f64)) * 1000.0).ceil() as u64;
            (0, wait_ms.max(1))
        }
    }

    #[inline]
    pub fn total_consumed(&self) -> u64 {
        self.fast_consumed_bytes.load(Ordering::Relaxed)
    }

    #[inline]
    pub fn limit_bps(&self) -> u64 {
        self.fast_rate_bps.load(Ordering::Acquire)
    }
}
