//! GitHub's rate limits as the reader meets them: what an answer says (`Signals`), how long the
//! queue must then do nothing (`decide`, a pure function), and who is waiting (`Throttle`).
//!
//! The headers count on every status, including the last successful request:
//! - `Retry-After` holds every resource for the stated number of seconds.
//! - `x-ratelimit-remaining: 0` with `x-ratelimit-reset` holds that resource until reset.
//! Only a 403 or 429 can signal a limit through its body, whatever the content type. Rate limit
//! or abuse detection text asks for a minute. When a header also names a time, the later end
//! wins in one decision. A bare 429 also asks for a minute.
//!
//! A 403 that says none of this (no access, a protected branch, a token without the scope) is a
//! refusal, not a limit: waiting would not change its answer, and the queue would stand still on a
//! problem only a person can fix.
use super::clock::{http_date, Mono};
use std::collections::BTreeMap;
use std::sync::{Arc, Mutex, PoisonError};

/// The primary limit is per hour; no wait is longer than that, whatever GitHub asks.
pub const MAX_WAIT_SECS: u64 = 3600;
/// A refusal this soon after a wait ended is a repeat: a wait with no time named doubles.
const REPEAT_WINDOW_SECS: u64 = 600;
/// GitHub's documentation: with no other word, wait at least a minute before asking again.
pub const SECONDARY_WAIT_SECS: u64 = 60;

/// What one answer says about the limits. Everything is optional: the headers are there on most
/// answers, not all.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Signals {
    pub status: u16,
    /// `x-ratelimit-remaining`
    pub remaining: Option<u64>,
    /// `x-ratelimit-reset`, seconds since the epoch
    pub reset: Option<u64>,
    /// GitHub's own clock (the `Date` header), seconds since the epoch: what `reset` is measured
    /// against, so a wrong clock on this machine does not make a hold longer or shorter.
    pub date: Option<u64>,
    /// `Retry-After`, in seconds
    pub retry_after: Option<u64>,
    /// `x-ratelimit-resource`: core, graphql, search, ... "core" when the answer does not say.
    pub resource: String,
    /// The refusal text, including answers sent as plain text.
    pub message: String,
}

/// The headers of an answer that matter here.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Heads {
    pub etag: Option<String>,
    pub retry_after: Option<u64>,
    pub remaining: Option<u64>,
    pub reset: Option<u64>,
    pub date: Option<u64>,
    pub resource: Option<String>,
    /// The client that made the request has already told the process's record of limits this answer.
    pub heard: bool,
}

impl Heads {
    /// Read them through `header` (a case-insensitive lookup). A `Retry-After` that is not a number
    /// of seconds (an HTTP date) is read as the default minute: the answer still asked for a wait.
    pub fn of(header: impl Fn(&str) -> Option<String>) -> Heads {
        let num = |n: &str| header(n).and_then(|v| v.trim().parse::<u64>().ok());
        Heads { etag: header("etag"), retry_after: header("retry-after").map(|v| v.trim().parse().unwrap_or(SECONDARY_WAIT_SECS)), remaining: num("x-ratelimit-remaining"), reset: num("x-ratelimit-reset"), date: header("date").and_then(|v| http_date(&v)), resource: header("x-ratelimit-resource"), heard: false }
    }

    /// What the answer says about the limits; `resource` is the one the request spends when the answer does not name it.
    pub fn signals(&self, status: u16, resource: &str, text: &str) -> Signals {
        let message = if matches!(status, 403 | 429) { text.to_string() } else { String::new() };
        Signals { status, remaining: self.remaining, reset: self.reset, date: self.date, retry_after: self.retry_after, resource: self.resource.clone().unwrap_or_else(|| resource.to_string()), message }
    }
}

/// How long to do nothing, and why in words: what an answer asks for.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Decision {
    pub secs: u64,
    pub why: String,
    /// A secondary limit (a `Retry-After`, a 429, the abuse words) is the token's, not a resource's:
    /// it holds every request to the host. A primary limit (no requests left) holds its own resource.
    pub all: bool,
    /// No time was named (the default minute): a repeat doubles it, up to `MAX_WAIT_SECS`.
    pub fallback: bool,
    /// What to say when GitHub asked for more than the queue waits: the header that asked.
    pub note: Option<String>,
}

/// A hold that is in force: until when on the monotonic clock (`Mono`), and why in words.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Wait {
    pub until: Mono,
    pub why: String,
}

impl Wait {
    pub fn secs_left(&self, now: Mono) -> u64 {
        self.until.since(now)
    }
}

fn names_a_limit(message: &str) -> bool {
    let m = message.to_ascii_lowercase();
    m.contains("rate limit") || m.contains("rate_limited") || m.contains("abuse detection")
}

/// The wait an answer asks for, or None when it asks for none. Pure: `wall` is this machine's clock
/// in seconds since the epoch, used for `reset` only when the answer has no `Date` of its own.
pub fn decide(s: &Signals, wall: u64) -> Option<Decision> {
    let now = s.date.unwrap_or(wall);
    let denied = matches!(s.status, 403 | 429);
    let text_limit = denied && names_a_limit(&s.message);
    let resource = if s.resource.is_empty() { "core" } else { s.resource.as_str() };
    let (asked, what, header, fallback, all) = if let Some(r) = s.retry_after {
        (r.max(1), format!("GitHub asks to wait {r} s (Retry-After, status {})", s.status), "Retry-After", false, true)
    } else if let (Some(0), Some(t)) = (s.remaining, s.reset) {
        (t.saturating_sub(now) + 1, "no requests left in this hour's allowance".to_string(), "x-ratelimit-reset", false, false)
    } else if denied && s.remaining == Some(0) {
        (SECONDARY_WAIT_SECS, "no requests left and no reset time given".to_string(), "", true, false)
    } else if s.status == 429 || text_limit {
        (SECONDARY_WAIT_SECS, format!("GitHub says it is limiting requests (status {})", s.status), "", true, true)
    } else {
        return None;
    };
    let secs = if text_limit { asked.max(SECONDARY_WAIT_SECS) } else { asked }.min(MAX_WAIT_SECS);
    let note = (asked > MAX_WAIT_SECS).then(|| format!("GitHub asked to stop for {asked} s ({header}); the queue waits {MAX_WAIT_SECS} s and tries again"));
    Some(Decision { secs, why: if all { format!("GitHub's secondary rate limit, seen on `{resource}` and holding every request: {what}; the queue does nothing for {secs} s and then goes on") } else { format!("GitHub's rate limit on `{resource}`: {what}; the queue does nothing for {secs} s and then goes on") }, all, fallback, note })
}

pub use super::resource_of;

/// The key of a wait that holds every resource (a secondary limit).
const EVERY_RESOURCE: &str = "*";

/// Who is waiting, by resource. One per token, shared by every reader of the process: a limit is
/// the token's, whichever queue ran into it. Ends are on the monotonic clock.
#[derive(Default)]
pub struct Throttle {
    waits: BTreeMap<String, Wait>,
    /// Per resource: how many waits with no time named followed each other, and when the last ended.
    streaks: BTreeMap<String, (u32, Mono)>,
}

impl Throttle {
    /// Remember what an answer asked for, from `now`: the later end of two waits on one resource stands.
    pub fn observe(&mut self, resource: &str, mut d: Decision, now: Mono) {
        let resource = if d.all { EVERY_RESOURCE } else { resource };
        if d.fallback {
            // A repeat soon after the last wait of this resource ended doubles: 1, 2, 4 ... minutes.
            let n = match self.streaks.get(resource) {
                Some((n, end)) if now.since(*end) < REPEAT_WINDOW_SECS => n + 1,
                _ => 1,
            };
            let secs = (d.secs << (n - 1).min(6)).min(MAX_WAIT_SECS);
            d.why = d.why.replace(&format!("for {} s", d.secs), &format!("for {secs} s"));
            d.secs = secs;
            self.streaks.insert(resource.to_string(), (n, now.plus(secs)));
        }
        let wait = Wait { until: now.plus(d.secs), why: d.why };
        match self.waits.get(resource) {
            Some(w) if w.until >= wait.until => {}
            _ => {
                self.waits.insert(resource.to_string(), wait);
            }
        }
    }

    /// The wait that stops requests of this resource, if one has not ended.
    pub fn blocks(&self, resource: &str, now: Mono) -> Option<&Wait> {
        [resource, EVERY_RESOURCE].iter().filter_map(|r| self.waits.get(*r)).filter(|w| w.until > now).max_by_key(|w| w.until)
    }

    /// The wait a whole pass is held by: a pass needs `core` and `graphql`, so the one that ends
    /// last of those still running holds it. None: go on.
    pub fn waiting(&self, now: Mono) -> Option<&Wait> {
        self.waits.iter().filter(|(r, w)| matches!(r.as_str(), "core" | "graphql") | (r.as_str() == EVERY_RESOURCE) && w.until > now).map(|(_, w)| w).max_by_key(|w| w.until)
    }
}

/// The process's one record of GitHub's limits. Every `Client` is made from one and asks it before
/// each request and tells it after each answer; a clone is the same record.
#[derive(Clone)]
pub struct Limits(Arc<Mutex<Throttle>>);

#[cfg(not(any(test, feature = "loopback-only")))]
static PROCESS: std::sync::OnceLock<Limits> = std::sync::OnceLock::new();

#[cfg(any(test, feature = "loopback-only"))]
thread_local! {
    /// In test builds each test (its own thread) has its own record, so that a limit one test
    /// provokes holds no other.
    static THIS_TEST: std::cell::RefCell<Option<Limits>> = const { std::cell::RefCell::new(None) };
}

impl Limits {
    /// The process's one record. There is no other way to get a `Limits`: no `Default`, no
    /// constructor, so no request can be made that does not ask and tell this record.
    #[cfg(not(any(test, feature = "loopback-only")))]
    pub fn of_process() -> Limits {
        PROCESS.get_or_init(|| Limits(Arc::new(Mutex::new(Throttle::default())))).clone()
    }

    /// In test builds: the record of the test's thread.
    #[cfg(any(test, feature = "loopback-only"))]
    pub fn of_process() -> Limits {
        THIS_TEST.with(|t| t.borrow_mut().get_or_insert_with(|| Limits(Arc::new(Mutex::new(Throttle::default())))).clone())
    }

    /// In test builds: a new record that is this test's from now on (a test that needs two
    /// processes' worth of independence, or a clean start).
    #[cfg(any(test, feature = "loopback-only"))]
    pub fn for_test() -> Limits {
        let fresh = Limits(Arc::new(Mutex::new(Throttle::default())));
        THIS_TEST.with(|t| *t.borrow_mut() = Some(fresh.clone()));
        fresh
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Throttle> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Remember what an answer asked for (see `Throttle::observe`).
    pub fn observe(&self, resource: &str, d: Decision, now: Mono) {
        self.lock().observe(resource, d, now);
    }

    /// The wait that stops requests of this resource, if one has not ended.
    pub fn blocks(&self, resource: &str, now: Mono) -> Option<Wait> {
        self.lock().blocks(resource, now).cloned()
    }

    /// The wait a whole pass is held by (see `Throttle::waiting`).
    pub fn waiting(&self, now: Mono) -> Option<Wait> {
        self.lock().waiting(now).cloned()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sig(status: u16) -> Signals {
        Signals { status, resource: "core".into(), ..Signals::default() }
    }

    const NOW: u64 = 1_000_000;

    #[test]
    fn the_decision_table() {
        let with = |f: &dyn Fn(&mut Signals)| {
            let mut s = sig(403);
            f(&mut s);
            s
        };
        // (what GitHub said, seconds to wait or None)
        let table: Vec<(Signals, Option<u64>)> = vec![
            // Ordinary answers and ordinary refusals: not a limit.
            (sig(200), None),
            (sig(404), None),
            (Signals { remaining: Some(4000), reset: Some(NOW + 100), ..sig(200) }, None),
            (with(&|s| s.message = "Resource not accessible by integration".into()), None),
            (with(&|s| s.message = "Must have admin rights to Repository.".into()), None),
            (with(&|s| { s.remaining = Some(4999); s.reset = Some(NOW + 3000); s.message = "Forbidden".into() }), None),
            (with(&|_| {}), None),
            // Retry-After: that many seconds, never less than one.
            (with(&|s| s.retry_after = Some(37)), Some(37)),
            (Signals { retry_after: Some(0), ..sig(429) }, Some(1)),
            (Signals { retry_after: Some(120), ..sig(503) }, Some(120)),
            (Signals { retry_after: Some(120), ..sig(200) }, Some(120)),
            (Signals { retry_after: Some(15), ..sig(404) }, Some(15)),
            // Retry-After beats the primary window when both are there.
            (with(&|s| { s.retry_after = Some(30); s.remaining = Some(0); s.reset = Some(NOW + 900) }), Some(30)),
            // The primary limit: until the reset, and a second more for the clock.
            (with(&|s| { s.remaining = Some(0); s.reset = Some(NOW + 900) }), Some(901)),
            (Signals { remaining: Some(0), reset: Some(NOW + 10), ..sig(403) }, Some(11)),
            (Signals { remaining: Some(0), reset: Some(NOW + 10), ..sig(304) }, Some(11)),
            (Signals { remaining: Some(0), reset: Some(NOW - 5), ..sig(403) }, Some(1)),
            (with(&|s| s.remaining = Some(0)), Some(SECONDARY_WAIT_SECS)),
            (Signals { remaining: Some(0), ..sig(200) }, None),
            (Signals { remaining: Some(0), reset: Some(NOW + 10), message: "API rate limit exceeded".into(), ..sig(403) }, Some(60)),
            (Signals { remaining: Some(0), reset: Some(NOW + 90), message: "API rate limit exceeded".into(), ..sig(403) }, Some(91)),
            // No longer than an hour, whatever the header says.
            (Signals { remaining: Some(0), reset: Some(NOW + 999_999), ..sig(403) }, Some(MAX_WAIT_SECS)),
            (with(&|s| s.retry_after = Some(999_999)), Some(MAX_WAIT_SECS)),
            // The secondary limit without a header: by its words, a minute.
            (with(&|s| s.message = "You have exceeded a secondary rate limit. Please wait a few minutes".into()), Some(60)),
            (with(&|s| s.message = "You have triggered an abuse detection mechanism.".into()), Some(60)),
            (Signals { message: "API rate limit exceeded for user ID 1".into(), ..sig(429) }, Some(60)),
            (sig(429), Some(60)),
            (Signals { message: "[{\"type\":\"RATE_LIMITED\",\"message\":\"API rate limit already exceeded\"}]".into(), ..sig(403) }, Some(60)),
            // The words on a status that is not a refusal are not read: a 404 whose
            // text happens to say it is not a limit.
            (Signals { message: "rate limit documentation".into(), ..sig(404) }, None),
        ];
        for (s, want) in table {
            assert_eq!(decide(&s, NOW).map(|w| w.secs), want, "{s:?}");
        }
        for status in 200..300 {
            let s = Signals { message: "rate limit".into(), ..sig(status) };
            assert_eq!(decide(&s, NOW), None, "{status}");
            let s = Signals { remaining: Some(0), reset: Some(NOW + 10), ..s };
            assert_eq!(decide(&s, NOW).map(|d| (d.secs, d.all)), Some((11, false)), "{status}");
            let s = Signals { retry_after: Some(90), reset: None, ..s };
            assert_eq!(decide(&s, NOW).map(|d| (d.secs, d.all)), Some((90, true)), "{status}");
        }
    }

    #[test]
    fn a_wait_names_the_resource_and_how_long() {
        let w = decide(&Signals { remaining: Some(0), reset: Some(NOW + 59), resource: "graphql".into(), ..sig(403) }, NOW).unwrap();
        assert_eq!(w.secs, 60);
        assert!(w.why.contains("`graphql`") && w.why.contains("60 s"), "{}", w.why);
        // No resource given: core.
        let w = decide(&Signals { status: 429, ..Signals::default() }, NOW).unwrap();
        assert!(w.why.contains("`core`"), "{}", w.why);
    }

    #[test]
    fn the_end_of_a_limit_is_measured_against_githubs_clock_not_this_machines() {
        // This machine's clock is an hour behind GitHub's: against it the reset would be an hour away.
        let s = Signals { remaining: Some(0), reset: Some(NOW + 100), date: Some(NOW), ..sig(403) };
        assert_eq!(decide(&s, NOW - 3600).map(|w| w.secs), Some(101));
        // ... and a hold, once seen, is on the monotonic clock: no wall clock can move it.
        let mut t = Throttle::default();
        t.observe("core", decide(&s, NOW - 3600).unwrap(), Mono(500));
        assert_eq!(t.blocks("core", Mono(500)).map(|w| w.secs_left(Mono(500))), Some(101));
        assert_eq!(t.blocks("core", Mono(560)).map(|w| w.secs_left(Mono(560))), Some(41));
        assert!(t.blocks("core", Mono(601)).is_none());
        // Without a Date of its own the answer is measured against this machine's clock.
        let s = Signals { date: None, ..s };
        assert_eq!(decide(&s, NOW).map(|w| w.secs), Some(101));
    }

    #[test]
    fn the_throttle_holds_until_the_latest_end_and_lets_go_by_itself() {
        let mut t = Throttle::default();
        let at = |s: u64| Mono(1000 + s);
        assert!(t.waiting(at(0)).is_none() && t.blocks("core", at(0)).is_none());
        let wait = |secs: u64| Decision { secs, why: format!("w{secs}"), all: false, fallback: false, note: None };
        t.observe("core", wait(30), at(0));
        t.observe("core", wait(10), at(0));
        t.observe("graphql", wait(50), at(0));
        assert_eq!(t.blocks("core", at(0)).map(|w| w.until), Some(at(30)), "the later end of one resource stands");
        assert!(t.blocks("search", at(0)).is_none(), "another resource is not held");
        assert_eq!(t.waiting(at(0)).map(|w| w.why.as_str()), Some("w50"));
        // core's wait is over at +30; graphql still holds the pass.
        assert!(t.blocks("core", at(30)).is_none());
        assert_eq!(t.waiting(at(40)).map(|w| w.why.as_str()), Some("w50"));
        assert!(t.waiting(at(50)).is_none(), "resumes alone, nobody has to clear it");
    }

    #[test]
    fn headers_are_read_as_numbers_and_a_date_for_retry_after_is_a_minute() {
        let h = |pairs: &'static [(&'static str, &'static str)]| Heads::of(move |n| pairs.iter().find(|(k, _)| *k == n).map(|(_, v)| v.to_string()));
        let got = h(&[("x-ratelimit-remaining", "0"), ("x-ratelimit-reset", "1797349670"), ("x-ratelimit-resource", "graphql"), ("etag", "W/\"a\""), ("date", "Tue, 15 Dec 2026 16:00:31 GMT")]);
        assert_eq!((got.remaining, got.reset, got.resource.as_deref(), got.etag.as_deref(), got.retry_after, got.date), (Some(0), Some(1_797_349_670), Some("graphql"), Some("W/\"a\""), None, Some(1_797_350_431)));
        assert_eq!(h(&[("retry-after", " 17 ")]).retry_after, Some(17));
        assert_eq!(h(&[("retry-after", "Wed, 21 Oct 2026 07:28:00 GMT")]).retry_after, Some(SECONDARY_WAIT_SECS));
        assert_eq!(h(&[("x-ratelimit-remaining", "lots")]).remaining, None);
        let s = h(&[]).signals(403, "core", "Forbidden");
        assert_eq!((s.resource.as_str(), s.status, decide(&s, 5)), ("core", 403, None));
    }

    #[test]
    fn a_wait_with_no_time_named_doubles_on_repeats_up_to_an_hour_and_a_long_ask_is_noted() {
        let mut t = Throttle::default();
        let d = |m: &str| decide(&Signals { message: m.into(), ..sig(403) }, NOW).unwrap();
        let mut now = Mono(1000);
        let mut got = Vec::new();
        for _ in 0..9 {
            t.observe("core", d("You have exceeded a secondary rate limit"), now);
            let left = t.blocks("core", now).map(|w| w.secs_left(now)).unwrap();
            got.push(left);
            now = now.plus(left + 1);
        }
        assert_eq!(got, vec![60, 120, 240, 480, 960, 1920, 3600, 3600, 3600], "doubling, never over an hour");
        // After a quiet stretch it starts at a minute again.
        t.observe("core", d("secondary rate limit"), now.plus(5000));
        assert_eq!(t.blocks("core", now.plus(5000)).map(|w| w.secs_left(now.plus(5000))), Some(60));
        // A header that asks for more than an hour is capped and says so.
        let long = decide(&Signals { retry_after: Some(86_400), ..sig(403) }, NOW).unwrap();
        assert_eq!(long.secs, MAX_WAIT_SECS);
        assert!(long.note.is_some_and(|n| n.contains("86400") && n.contains("Retry-After")));
        assert!(decide(&Signals { retry_after: Some(30), ..sig(403) }, NOW).unwrap().note.is_none());
    }

    #[test]
    fn a_primary_search_limit_does_not_hold_the_pass_but_a_secondary_one_does() {
        let now = Mono(1000);
        let mut t = Throttle::default();
        t.observe("search", decide(&Signals { remaining: Some(0), reset: Some(NOW + 100), resource: "search".into(), ..sig(403) }, NOW).unwrap(), now);
        assert!(t.blocks("search", now).is_some() && t.waiting(now).is_none(), "a pass needs core and graphql: the search allowance does not hold it");
        t.observe("core", decide(&Signals { retry_after: Some(30), ..sig(403) }, NOW).unwrap(), now);
        assert!(t.waiting(now).is_some());
    }

    #[test]
    fn a_secondary_limit_holds_every_resource_and_a_primary_one_only_its_own() {
        let now = Mono(1000);
        let mut t = Throttle::default();
        // A primary limit on `core` (no requests left) holds `core` alone.
        let primary = decide(&Signals { remaining: Some(0), reset: Some(NOW + 100), ..sig(403) }, NOW).unwrap();
        assert!(!primary.all);
        t.observe("core", primary, now);
        assert!(t.blocks("core", now).is_some());
        assert!(t.blocks("graphql", now).is_none() && t.blocks("search", now).is_none(), "a primary limit is its resource's");
        // A secondary limit seen on `core` (a Retry-After, or the abuse words, or a bare 429) holds all.
        for s in [Signals { retry_after: Some(30), ..sig(403) }, Signals { message: "You have exceeded a secondary rate limit".into(), ..sig(403) }, sig(429)] {
            let mut t = Throttle::default();
            let d = decide(&s, NOW).unwrap();
            assert!(d.all, "{}", d.why);
            t.observe("core", d, now);
            for r in ["core", "graphql", "search"] {
                assert!(t.blocks(r, now).is_some(), "a secondary limit seen on `core` holds `{r}` too");
            }
            assert!(t.waiting(now).is_some());
            assert!(t.blocks("graphql", now.plus(4000)).is_none(), "and ends");
        }
    }

    #[test]
    fn search_has_its_own_allowance() {
        assert_eq!((resource_of("/search/issues?q=x"), resource_of("/repos/o/r/issues"), resource_of("/user")), ("search", "core", "core"));
    }
}
