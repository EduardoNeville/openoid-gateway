use std::sync::Mutex;
use std::time::{Duration, Instant};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BreakerStatus {
    Closed,
    Open,
    HalfOpen,
}

#[derive(Debug)]
enum State {
    Closed { failures: u32 },
    Open { until: Instant },
    HalfOpen,
}

#[derive(Debug)]
pub struct Breaker {
    failures_to_open: u32,
    open_for: Duration,
    state: Mutex<State>,
}

impl Breaker {
    pub fn new(failures_to_open: u32, open_for: Duration) -> Self {
        Self {
            failures_to_open: failures_to_open.max(1),
            open_for,
            state: Mutex::new(State::Closed { failures: 0 }),
        }
    }

    /// True when a request may proceed. An expired open breaker admits one half-open probe.
    pub fn allow(&self) -> bool {
        self.allow_at(Instant::now())
    }

    pub fn allow_at(&self, now: Instant) -> bool {
        let mut state = self.state.lock().unwrap();
        match *state {
            State::Closed { .. } => true,
            State::Open { until } => {
                if now >= until {
                    *state = State::HalfOpen;
                    true
                } else {
                    false
                }
            }
            State::HalfOpen => false,
        }
    }

    pub fn record_success(&self) {
        *self.state.lock().unwrap() = State::Closed { failures: 0 };
    }

    pub fn record_failure(&self) {
        self.record_failure_at(Instant::now());
    }

    pub fn record_failure_at(&self, now: Instant) {
        let mut state = self.state.lock().unwrap();
        match *state {
            State::Closed { failures } => {
                let next = failures + 1;
                if next >= self.failures_to_open {
                    *state = State::Open {
                        until: now + self.open_for,
                    };
                } else {
                    *state = State::Closed { failures: next };
                }
            }
            State::HalfOpen | State::Open { .. } => {
                *state = State::Open {
                    until: now + self.open_for,
                };
            }
        }
    }

    pub fn status(&self) -> BreakerStatus {
        let state = self.state.lock().unwrap();
        match *state {
            State::Closed { .. } => BreakerStatus::Closed,
            State::Open { .. } => BreakerStatus::Open,
            State::HalfOpen => BreakerStatus::HalfOpen,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn opens_after_consecutive_failures() {
        let breaker = Breaker::new(3, Duration::from_secs(15));
        let t0 = Instant::now();
        assert_eq!(breaker.status(), BreakerStatus::Closed);
        breaker.record_failure_at(t0);
        breaker.record_failure_at(t0);
        assert_eq!(breaker.status(), BreakerStatus::Closed);
        breaker.record_failure_at(t0);
        assert_eq!(breaker.status(), BreakerStatus::Open);
        assert!(!breaker.allow_at(t0));
        assert!(!breaker.allow_at(t0 + Duration::from_secs(14)));
    }

    #[test]
    fn success_resets_consecutive_failure_count() {
        let breaker = Breaker::new(3, Duration::from_secs(15));
        let t0 = Instant::now();
        breaker.record_failure_at(t0);
        breaker.record_failure_at(t0);
        breaker.record_success();
        breaker.record_failure_at(t0);
        breaker.record_failure_at(t0);
        assert_eq!(breaker.status(), BreakerStatus::Closed);
        assert!(breaker.allow_at(t0));
    }

    #[test]
    fn half_open_probe_success_closes() {
        let breaker = Breaker::new(2, Duration::from_secs(15));
        let t0 = Instant::now();
        breaker.record_failure_at(t0);
        breaker.record_failure_at(t0);
        assert!(!breaker.allow_at(t0));
        let t1 = t0 + Duration::from_secs(15);
        assert!(breaker.allow_at(t1));
        // Only one probe is admitted while half-open.
        assert!(!breaker.allow_at(t1));
        assert_eq!(breaker.status(), BreakerStatus::HalfOpen);
        breaker.record_success();
        assert_eq!(breaker.status(), BreakerStatus::Closed);
        assert!(breaker.allow_at(t1));
    }

    #[test]
    fn half_open_probe_failure_reopens() {
        let breaker = Breaker::new(2, Duration::from_secs(15));
        let t0 = Instant::now();
        breaker.record_failure_at(t0);
        breaker.record_failure_at(t0);
        let t1 = t0 + Duration::from_secs(15);
        assert!(breaker.allow_at(t1));
        breaker.record_failure_at(t1);
        assert_eq!(breaker.status(), BreakerStatus::Open);
        assert!(!breaker.allow_at(t1 + Duration::from_secs(14)));
        assert!(breaker.allow_at(t1 + Duration::from_secs(15)));
    }
}
