use std::time::Duration;
use tokio::sync::Mutex;
use tokio::time::Instant;

/// Strict global token-pacing rate limiter shared across all async workers.
/// Ensures outbound HTTP requests never exceed `rps` requests per second.
pub struct RateLimiter {
    interval: Duration,
    next_slot: Mutex<Instant>,
}

impl RateLimiter {
    /// 비유한 값(NaN·inf)·0 이하는 `Duration::from_secs_f64` 에서 패닉하므로 1 rps 로 접는다 (#767).
    /// CLI 는 이 값에 닿기 전에 인자를 거부하지만, 단독 CLI·라이브러리 호출도 패닉하지 않아야 한다.
    pub fn new(rps: f64) -> Self {
        let clamped = if rps.is_finite() {
            rps.clamp(0.5, 20.0)
        } else {
            1.0
        };
        Self {
            interval: Duration::from_secs_f64(1.0 / clamped),
            next_slot: Mutex::new(Instant::now()),
        }
    }

    #[cfg(test)]
    pub fn interval(&self) -> Duration {
        self.interval
    }

    pub async fn acquire(&self) {
        let wait = {
            let mut next = self.next_slot.lock().await;
            let now = Instant::now();
            if now < *next {
                let w = *next - now;
                *next += self.interval;
                w
            } else {
                *next = now + self.interval;
                Duration::ZERO
            }
        };
        if !wait.is_zero() {
            tokio::time::sleep(wait).await;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn paces_requests_globally() {
        let limiter = RateLimiter::new(20.0); // 50ms interval
        let start = Instant::now();
        for _ in 0..4 {
            limiter.acquire().await;
        }
        let elapsed = start.elapsed();
        assert!(
            elapsed >= Duration::from_millis(135),
            "expected >= 135ms for 4 slots at 20 rps, got {:?}",
            elapsed
        );
    }

    #[test]
    fn clamps_rps() {
        let low = RateLimiter::new(0.1);
        assert_eq!(low.interval(), Duration::from_secs(2));
        let high = RateLimiter::new(100.0);
        assert_eq!(high.interval(), Duration::from_millis(50));
    }

    #[test]
    fn non_finite_rps_does_not_panic() {
        // NaN·inf 는 Duration::from_secs_f64 에서 패닉하므로 1 rps 로 접는다 (#767).
        for bad in [f64::NAN, f64::INFINITY, f64::NEG_INFINITY] {
            let limiter = RateLimiter::new(bad);
            assert_eq!(limiter.interval(), Duration::from_secs(1), "rps {bad}");
        }
        // 0·음수는 유한하므로 하한(0.5 rps)으로 클램프된다.
        for zero in [0.0, -1.0] {
            let limiter = RateLimiter::new(zero);
            assert_eq!(limiter.interval(), Duration::from_secs(2), "rps {zero}");
        }
    }
}
