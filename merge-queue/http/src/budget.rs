//! What the process may still ask of GitHub for looks at pull requests it has not seen before: a
//! request budget, per process, shared by every queue in it. When GitHub says to stop is `limit.rs`
//! (the one place that records a limit answer and holds a pass); this is only how fast a first look
//! at thousands of pull requests may go.
#[cfg(not(any(test, feature = "loopback-only")))]
use std::sync::Mutex;

/// Requests a minute the first look at new pull requests may use (`[queue] requests_per_minute`).
pub const DEFAULT_PER_MINUTE: u32 = 300;

/// A budget that fills at a steady rate (a bucket the size of one minute).
pub struct Budget {
    per_minute: u32,
    tokens: f64,
    at: f64,
}

impl Budget {
    pub const fn new() -> Budget {
        Budget { per_minute: DEFAULT_PER_MINUTE, tokens: DEFAULT_PER_MINUTE as f64, at: 0.0 }
    }

    pub fn set_per_minute(&mut self, n: u32) {
        self.per_minute = n.max(1);
        self.tokens = self.tokens.min(self.per_minute as f64);
    }

    fn fill(&mut self, now: f64) {
        let rate = self.per_minute as f64 / 60.0;
        if self.at > 0.0 && now > self.at {
            self.tokens = (self.tokens + (now - self.at) * rate).min(self.per_minute as f64);
        }
        self.at = now;
    }

    /// Whether a look at a pull request not seen before may start now.
    pub fn may_look(&mut self, now: f64) -> bool {
        self.fill(now);
        self.tokens >= 1.0
    }

    /// Takes the requests a look made out of the budget (it may go below nothing by one look, never
    /// by more than a minute's worth).
    pub fn spend(&mut self, n: u64, now: f64) {
        self.fill(now);
        self.tokens = (self.tokens - n as f64).max(-(self.per_minute as f64));
    }
}

#[cfg(not(any(test, feature = "loopback-only")))]
static GLOBAL: Mutex<Budget> = Mutex::new(Budget::new());

#[cfg(not(any(test, feature = "loopback-only")))]
fn with<T>(f: impl FnOnce(&mut Budget) -> T) -> T {
    f(&mut GLOBAL.lock().unwrap_or_else(|e| e.into_inner()))
}

// As with Limits, each test thread represents an independent process.
#[cfg(any(test, feature = "loopback-only"))]
fn with<T>(f: impl FnOnce(&mut Budget) -> T) -> T {
    thread_local! {
        static BUDGET: std::cell::RefCell<Budget> = const { std::cell::RefCell::new(Budget::new()) };
    }
    BUDGET.with_borrow_mut(f)
}

fn clock() -> f64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0.0, |d| d.as_secs_f64())
}

pub fn set_per_minute(n: u32) {
    with(|l| l.set_per_minute(n));
}

pub fn may_look() -> bool {
    with(|l| l.may_look(clock()))
}

/// Admit one cold GET and charge its attempt under the same lock.
pub fn take_request() -> bool {
    with(|l| {
        let now = clock();
        if !l.may_look(now) {
            return false;
        }
        l.spend(1, now);
        true
    })
}

pub fn spend(n: u64) {
    with(|l| l.spend(n, clock()));
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_partial_refill_cannot_pay_for_a_second_request() {
        let mut b = Budget::new();
        b.set_per_minute(1);
        b.spend(1, 100.0);
        assert!(!b.may_look(159.0));
        assert!(b.may_look(160.0));
    }

    #[test]
    fn the_first_look_may_use_a_minutes_worth_then_a_steady_rate() {
        let mut l = Budget::new();
        l.set_per_minute(300);
        let mut looks = 0;
        while l.may_look(1000.0) {
            l.spend(6, 1000.0);
            looks += 1;
        }
        assert!((50..=52).contains(&looks), "300 requests at 6 a look: {looks}");
        assert!(l.may_look(1000.0 + 61.0), "after a minute the budget is back");
    }
}
