//! The clock the reader's timers run on: seconds that only move forward.
//!
//! How long a rate limit holds, how old a listing is, when a doubt about a listing ends: each is a
//! difference of two `Mono`, so a wall clock that is set back (or forward) neither lengthens a hold
//! nor stops a periodic read. The wall clock is read in two places only: to put a time on what is
//! shown to a person, and, when GitHub names the end of a limit as a time of day, to turn that into
//! a number of seconds against GitHub's own `Date` header (see `limit::decide`), never against this
//! machine's clock when the header is there.
use std::sync::OnceLock;
use std::time::Instant;

/// Seconds on a clock nobody can set: since this process first asked, plus one (zero is never a
/// time, so a field that was never set is told from one that was set at the start).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Mono(pub u64);

impl Mono {
    pub fn now() -> Mono {
        static START: OnceLock<Instant> = OnceLock::new();
        Mono(START.get_or_init(Instant::now).elapsed().as_secs() + 1)
    }

    pub fn plus(self, secs: u64) -> Mono {
        Mono(self.0.saturating_add(secs))
    }

    /// Seconds from `earlier` to `self`; zero when `earlier` is not earlier.
    pub fn since(self, earlier: Mono) -> u64 {
        self.0.saturating_sub(earlier.0)
    }
}

/// An HTTP `Date` header ("Tue, 15 Dec 2026 16:00:31 GMT") as seconds since the epoch.
pub fn http_date(s: &str) -> Option<u64> {
    let p: Vec<&str> = s.split_whitespace().collect();
    if p.len() != 6 || p[5] != "GMT" {
        return None;
    }
    let day: i64 = p[1].parse().ok()?;
    let month = ["Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec"].iter().position(|m| *m == p[2])? as i64 + 1;
    let year: i64 = p[3].parse().ok()?;
    let t: Vec<i64> = p[4].split(':').map(|x| x.parse().ok()).collect::<Option<_>>()?;
    if t.len() != 3 || !(1..=31).contains(&day) || t[0] > 23 || t[1] > 59 || t[2] > 60 {
        return None;
    }
    // Days from 1970-01-01 to the date (the civil-from-days algorithm, run backwards).
    let y = if month <= 2 { year - 1 } else { year };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let doy = (153 * (if month > 2 { month - 3 } else { month + 9 }) + 2) / 5 + day - 1;
    let days = era * 146_097 + yoe * 365 + yoe / 4 - yoe / 100 + doy - 719_468;
    u64::try_from(days * 86_400 + t[0] * 3600 + t[1] * 60 + t[2]).ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_clock_only_moves_forward_and_differences_do_not_underflow() {
        let (a, b) = (Mono::now(), Mono::now());
        assert!(b >= a && a.0 >= 1);
        assert_eq!(Mono(10).plus(5), Mono(15));
        assert_eq!(Mono(15).since(Mono(10)), 5);
        assert_eq!(Mono(10).since(Mono(15)), 0, "a later time given as the earlier one is zero, not a huge number");
        assert_eq!(Mono(u64::MAX).plus(5), Mono(u64::MAX));
    }

    #[test]
    fn http_dates_are_read_and_nonsense_is_refused() {
        // Checked against `date -u -d @N` for each.
        assert_eq!(http_date("Thu, 01 Jan 1970 00:00:00 GMT"), Some(0));
        assert_eq!(http_date("Tue, 15 Dec 2026 16:00:31 GMT"), Some(1_797_350_431));
        assert_eq!(http_date("Sat, 29 Feb 2020 23:59:59 GMT"), Some(1_583_020_799));
        assert_eq!(http_date("Tue, 15 Dec 2026 16:00:31 UTC"), None);
        assert_eq!(http_date("15 Dec 2026"), None);
        assert_eq!(http_date("Tue, 32 Dec 2026 16:00:31 GMT"), None);
        assert_eq!(http_date("Tue, 15 Foo 2026 16:00:31 GMT"), None);
        assert_eq!(http_date("Tue, 15 Dec 2026 25:00:31 GMT"), None);
    }
}
