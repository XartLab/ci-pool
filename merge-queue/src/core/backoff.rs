//! How long the queue leaves GitHub alone after it refused to move the base branch for a reason
//! other than "it moved": a few refusals are asked again at once, then a wait that doubles.

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Backoff {
    /// Refusals in a row that are asked again at the next pass, before any wait.
    pub grace: u32,
    /// The first wait after the grace; it doubles with each refusal after it.
    pub first_secs: u64,
    /// The longest wait.
    pub cap_secs: u64,
}

impl Backoff {
    /// What the queue did before these were settings: a minute, doubling, up to half an hour.
    pub const TODAY: Backoff = Backoff { grace: 0, first_secs: 60, cap_secs: 1800 };

    /// Seconds to wait after the `tries`-th refusal in a row (the first is 1). 0: the next pass.
    pub fn wait(&self, tries: u32) -> u64 {
        if tries <= self.grace {
            return 0;
        }
        let doublings = (tries - self.grace - 1).min(32);
        self.first_secs.saturating_mul(1u64 << doublings).min(self.cap_secs)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn refusals_wait_after_the_grace_doubling_up_to_the_cap() {
        let today: Vec<u64> = (1..=7).map(|t| Backoff::TODAY.wait(t)).collect();
        assert_eq!(today, vec![60, 120, 240, 480, 960, 1800, 1800]);
        // Mergify's numbers: five refusals asked again at once, then 30 min doubling to 2 h.
        let m = Backoff { grace: 5, first_secs: 1800, cap_secs: 7200 };
        assert_eq!((1..=9).map(|t| m.wait(t)).collect::<Vec<_>>(), vec![0, 0, 0, 0, 0, 1800, 3600, 7200, 7200]);
        assert_eq!(m.wait(u32::MAX), 7200);
    }
}
