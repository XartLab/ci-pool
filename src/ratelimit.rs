//! What the client does when GitHub says its allowance is used up. Pure: `verdict` takes what the
//! client has seen and the time and says whether a call may go; `Limit` keeps what the answers
//! said. The client asks `gate` before every request, so a pool that is limited sends nothing
//! that needs the limited quota until it lifts, says so once, and goes on by itself.
//!
//! - A wait is per quota: GitHub keeps the allowance of REST (`core`), of GraphQL and of search
//!   apart (`x-ratelimit-resource`), and a secondary limit (too fast, too many at once; named by
//!   `Retry-After` or by the text of the refusal) apart from those. A call is held only by the
//!   waits of the quota it uses.
//! - There are two kinds of caller. `First` is what the pool needs to run jobs (start a runner,
//!   see what waits). `Background` is the rest (the health report, discovery, run-again rounds,
//!   comments, cancelling replaced runs). Background stops when less than `RESERVE_PERCENT` of
//!   a quota's allowance is left, so it can never be the one that empties it, and a secondary
//!   limit that background work caused holds the first kind for the time GitHub named, not for
//!   the longer wait background work backs off for.
//! - Time is the process's own clock (seconds since it started). What GitHub gives as a time of
//!   day (`x-ratelimit-reset`) is turned into a distance from now once, when it is seen and
//!   never longer than `MAX_WAIT_SECS`, so a clock set back cannot stretch a wait.

use std::collections::{BTreeMap, BTreeSet};

/// How long to wait for a secondary limit that names no time, at first. GitHub asks for at
/// least a minute; each limit in a row doubles it.
pub const SECONDARY_BASE_SECS: i64 = 60;
/// The longest one wait lasts: the hour an allowance covers, and a minute over.
pub const MAX_WAIT_SECS: i64 = 3660;
/// Background callers leave this part of a quota's allowance to the first kind. When starting
/// jobs and what they need use more than the rest (80%) of an allowance every hour, background
/// work gets nothing in it for as long as that goes on: the pool says how long it has waited
/// (`Limit::starved`, `status.json`, the overview and `doctor`) instead of leaving it unseen.
pub const RESERVE_PERCENT: i64 = 20;
/// Background work that has waited this long (seconds) for a quota is worth saying so about.
pub const STARVED_SAID_SECS: i64 = 600;

/// The allowance a request is counted against.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Bucket {
    Core,
    Graphql,
    Search,
    Other,
}

impl Bucket {
    /// From `x-ratelimit-resource`.
    pub fn of_resource(name: &str) -> Bucket {
        match name {
            "core" => Bucket::Core,
            "graphql" => Bucket::Graphql,
            "search" | "code_search" => Bucket::Search,
            _ => Bucket::Other,
        }
    }

    /// What a request to `path` is counted against, before GitHub has said.
    pub fn of_path(path: &str) -> Bucket {
        if path.starts_with("/graphql") {
            Bucket::Graphql
        } else if path.starts_with("/search/") {
            Bucket::Search
        } else {
            Bucket::Core
        }
    }

    pub fn name(self) -> &'static str {
        match self {
            Bucket::Core => "REST",
            Bucket::Graphql => "GraphQL",
            Bucket::Search => "search",
            Bucket::Other => "other",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Class {
    First,
    Background,
}

/// What one answer said about the limits.
#[derive(Clone, Debug, PartialEq)]
pub struct Seen {
    pub status: u16,
    pub bucket: Bucket,
    /// `x-ratelimit-remaining`.
    pub remaining: Option<i64>,
    /// `x-ratelimit-limit`.
    pub limit: Option<i64>,
    /// `x-ratelimit-reset`: when the allowance comes back, in seconds since 1970.
    pub reset: Option<i64>,
    /// `Retry-After`: seconds.
    pub retry_after: Option<i64>,
    /// The error message of a refusal says "secondary rate limit" (or "abuse").
    pub secondary_text: bool,
}

impl Seen {
    pub fn new(status: u16, bucket: Bucket) -> Seen {
        Seen { status, bucket, remaining: None, limit: None, reset: None, retry_after: None, secondary_text: false }
    }
}

/// Why a call is held.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Source {
    /// The quota is used up.
    Exhausted(Bucket),
    /// A background call, and what is left of the quota belongs to the first kind.
    Reserve(Bucket),
    Secondary,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Wait {
    pub source: Source,
    /// No call of this kind goes before this (process seconds).
    pub until: i64,
}

#[derive(Clone, Copy, Debug)]
struct Quota {
    limit: i64,
    remaining: i64,
    /// When it comes back (process seconds, at most `MAX_WAIT_SECS` after it was seen).
    resets_at: i64,
}

/// The wait after `streak` secondary limits in a row that named no time.
pub fn backoff(streak: u32) -> i64 {
    (SECONDARY_BASE_SECS << streak.min(6)).min(MAX_WAIT_SECS)
}

/// What `x-ratelimit-reset` (seconds since 1970) means in process time: how far it is from the
/// wall clock now, kept to `MAX_WAIT_SECS` at most, added to the process clock now (a time that
/// has passed is a deadline that has passed).
pub fn deadline(reset_epoch: i64, wall: i64, now: i64) -> i64 {
    if reset_epoch < wall {
        return now - 1;
    }
    now + (reset_epoch - wall).min(MAX_WAIT_SECS)
}

/// What the answers said, by quota, and the secondary limit.
#[derive(Debug, Default)]
pub struct Limit {
    quotas: BTreeMap<Bucket, Quota>,
    /// The secondary limit: until when each kind of caller waits.
    first_until: i64,
    background_until: i64,
    /// Secondary limits in a row that named no time: each doubles the wait of background work.
    streak: u32,
    /// The waits that were said in the log and have not ended: (why, who).
    said: BTreeSet<(Source, Class)>,
    /// Since when each quota has turned background calls away to keep its reserve (process
    /// seconds): cleared when one goes.
    starved: BTreeMap<Bucket, i64>,
}

/// Whether a call of `class` that counts against `bucket` may go at `now`, and if not, for
/// how long. The longest of the waits that hold it.
pub fn verdict(l: &Limit, class: Class, bucket: Bucket, now: i64) -> Option<Wait> {
    held(l, class, bucket, now).into_iter().max_by_key(|w| w.until)
}

/// Every wait that holds such a call.
fn held(l: &Limit, class: Class, bucket: Bucket, now: i64) -> Vec<Wait> {
    let mut held: Vec<Wait> = Vec::new();
    if let Some(q) = l.quotas.get(&bucket).filter(|q| now <= q.resets_at) {
        let until = q.resets_at + 1;
        if q.remaining <= 0 {
            held.push(Wait { source: Source::Exhausted(bucket), until });
        } else if class == Class::Background && q.limit > 0 && q.remaining * 100 < q.limit * RESERVE_PERCENT {
            held.push(Wait { source: Source::Reserve(bucket), until });
        }
    }
    let secondary = if class == Class::First { l.first_until } else { l.background_until.max(l.first_until) };
    if secondary > now {
        held.push(Wait { source: Source::Secondary, until: secondary.min(now + MAX_WAIT_SECS) });
    }
    held
}

fn span(secs: i64) -> String {
    if secs >= 7200 {
        format!("{} h", secs / 3600)
    } else if secs >= 120 {
        format!("{} min", secs / 60)
    } else {
        format!("{secs} s")
    }
}

impl Limit {
    /// Takes one answer: the quota it reports, and a refusal's meaning. `wall` is the time of day
    /// and `now` the process clock (seconds), at the moment it came.
    pub fn observe(&mut self, s: &Seen, class: Class, wall: i64, now: i64) {
        let refused = s.status == 429 || s.status == 403;
        let before = self.quotas.get(&s.bucket).copied();
        if let Some(remaining) = s.remaining {
            let resets_at = match s.reset {
                Some(r) => deadline(r, wall, now),
                None => before.map(|q| q.resets_at).unwrap_or(now),
            };
            self.quotas.insert(s.bucket, Quota { limit: s.limit.or(before.map(|q| q.limit)).unwrap_or(0), remaining, resets_at });
            // Refused with nothing left and no time that lies ahead: a minute, as GitHub asks.
            if refused && remaining <= 0 && resets_at <= now {
                if let Some(q) = self.quotas.get_mut(&s.bucket) {
                    q.resets_at = now + SECONDARY_BASE_SECS;
                }
            }
        }
        if refused {
            if let Some(secs) = s.retry_after {
                let until = now + secs.clamp(1, MAX_WAIT_SECS);
                self.first_until = self.first_until.max(until);
                self.background_until = self.background_until.max(until);
            } else if s.remaining != Some(0) && (s.status == 429 || s.secondary_text) {
                let wait = backoff(self.streak);
                if self.background_until <= now && self.first_until <= now {
                    self.streak = self.streak.saturating_add(1);
                }
                self.background_until = self.background_until.max(now + wait);
                // Background work caused it: the first kind waits the minute GitHub asks for, not the backoff.
                self.first_until = self.first_until.max(now + if class == Class::First { wait } else { SECONDARY_BASE_SECS });
            }
        } else if s.status < 400 && self.background_until <= now && self.first_until <= now {
            self.streak = 0;
        }
    }

    /// Asked before a request. `Some(wait)`: it must not go. The lines are for the log: a wait
    /// is said when it is first met, and the end of each said wait once, when it has passed.
    /// `iso` shows a process time as a time of day.
    pub fn gate(&mut self, class: Class, bucket: Bucket, now: i64, iso: &dyn Fn(i64) -> String) -> (Option<Wait>, Vec<String>) {
        let mut lines = Vec::new();
        let over: Vec<Bucket> = self.starved.keys().copied().filter(|b| !reserve_holds(self, *b, now)).collect();
        for b in over {
            self.starved.remove(&b);
        }
        let ended: Vec<(Source, Class)> = self.said.iter().copied().filter(|(src, who)| !held(self, *who, bucket_of(*src, bucket), now).iter().any(|w| w.source == *src)).collect();
        for e in ended {
            self.said.remove(&e);
            lines.push(format!("rate limit over: {} goes again ({})", who_words(e.1), self.source_words(e.0)));
        }
        let wait = verdict(self, class, bucket, now);
        if let (Class::Background, Some(Source::Reserve(b))) = (class, wait.map(|w| w.source)) {
            self.starved.entry(b).or_insert(now); // what is no longer held back was dropped above
        }
        if let Some(w) = wait {
            if self.said.insert((w.source, class)) {
                lines.push(format!("rate limited: {}: {} {} until {} (in {}), then it goes on by itself", self.source_words(w.source), who_words(class), if class == Class::First { "waits" } else { "are held" }, iso(w.until), span(w.until - now)));
            }
        }
        (wait, lines)
    }

    fn source_words(&self, src: Source) -> String {
        match src {
            Source::Exhausted(b) => format!("GitHub's allowance of {} requests is used up", b.name()),
            Source::Reserve(b) => match self.quotas.get(&b) {
                Some(q) => format!("{} of {} {} requests are left, and they are kept for starting jobs", q.remaining, q.limit, b.name()),
                None => format!("the {} allowance is nearly used up", b.name()),
            },
            Source::Secondary => "GitHub asked for fewer requests".to_string(),
        }
    }

    /// What the overview says while something is held: one phrase per wait now in force, for
    /// the first kind and then for background work.
    pub fn why(&self, now: i64, iso: &dyn Fn(i64) -> String) -> Vec<String> {
        let mut out: Vec<String> = Vec::new();
        for class in [Class::First, Class::Background] {
            for bucket in [Bucket::Core, Bucket::Graphql, Bucket::Search, Bucket::Other] {
                if let Some(w) = verdict(self, class, bucket, now) {
                    let line = format!("{}: {} until {} (in {}); the pool goes on by itself", self.source_words(w.source), who_words_held(class), iso(w.until), span(w.until - now));
                    if !out.contains(&line) {
                        out.push(line);
                    }
                }
            }
        }
        out
    }

    /// What the first kind of call waits for on the REST quota (the words of a waiting job).
    pub fn why_first(&self, now: i64, iso: &dyn Fn(i64) -> String) -> Option<String> {
        verdict(self, Class::First, Bucket::Core, now).map(|w| format!("{}: nothing is requested until {} (in {}); the pool goes on by itself", self.source_words(w.source), iso(w.until), span(w.until - now)))
    }

    /// For how long (seconds) background work has been turned away from a quota to keep its
    /// reserve, and has had no call through since: the longest over the quotas. `None` when it is
    /// not held for that now.
    pub fn starved(&self, now: i64) -> Option<i64> {
        self.starved.iter().filter(|(b, _)| reserve_holds(self, **b, now)).map(|(_, since)| (now - since).max(0)).max()
    }

    /// The allowance of a quota left at the last answer.
    pub fn remaining(&self, b: Bucket) -> Option<i64> {
        self.quotas.get(&b).map(|q| q.remaining)
    }
}

/// Whether the reserve of `bucket` holds background calls at `now`.
fn reserve_holds(l: &Limit, bucket: Bucket, now: i64) -> bool {
    held(l, Class::Background, bucket, now).iter().any(|w| matches!(w.source, Source::Reserve(_)))
}

/// A source is about one quota, or none (secondary): which `bucket` to ask `verdict` about.
fn bucket_of(src: Source, otherwise: Bucket) -> Bucket {
    match src {
        Source::Exhausted(b) | Source::Reserve(b) => b,
        Source::Secondary => otherwise,
    }
}

fn who_words(c: Class) -> &'static str {
    match c {
        Class::First => "starting jobs and what they need",
        Class::Background => "background work (health report, discovery, run-again rounds, comments)",
    }
}

fn who_words_held(c: Class) -> &'static str {
    match c {
        Class::First => "starting jobs and what they need waits",
        Class::Background => "background work (health report, discovery, run-again rounds, comments) is held",
    }
}

/// The error of a request that was not sent because a limit holds it back until `until` (text).
pub fn wait_error(until: &str) -> String {
    format!("{WAIT_ERROR} {until}")
}

const WAIT_ERROR: &str = "rate limited: no request until";

/// Whether `e` is the error of a request that was not sent for a limit (and so says nothing
/// about the request itself).
pub fn is_wait(e: &str) -> bool {
    e.starts_with(WAIT_ERROR)
}

#[cfg(test)]
mod tests {
    use super::*;

    const NOW: i64 = 5_000;
    const WALL: i64 = 1_800_000_000;

    fn iso(t: i64) -> String {
        format!("t{t}")
    }

    fn seen(status: u16, bucket: Bucket, remaining: Option<i64>, reset_in: Option<i64>, retry_after: Option<i64>) -> Seen {
        Seen { status, bucket, remaining, limit: Some(5000), reset: reset_in.map(|r| WALL + r), retry_after, secondary_text: false }
    }

    fn after(answers: &[(Seen, Class)], now: i64) -> Limit {
        let mut l = Limit::default();
        for (s, c) in answers {
            l.observe(s, *c, WALL, now);
        }
        l
    }

    fn goes(l: &Limit, class: Class, bucket: Bucket, now: i64) -> Option<(Source, i64)> {
        verdict(l, class, bucket, now).map(|w| (w.source, w.until))
    }

    #[test]
    fn a_table_of_who_waits_for_what() {
        use Bucket::*;
        use Class::*;
        let nothing = Limit::default();
        let core_used_up = after(&[(seen(403, Core, Some(0), Some(600), None), First)], NOW);
        let core_low = after(&[(seen(200, Core, Some(900), Some(600), None), First)], NOW);
        let core_enough = after(&[(seen(200, Core, Some(1000), Some(600), None), First)], NOW);
        let graphql_used_up = after(&[(seen(200, Graphql, Some(0), Some(300), None), Background)], NOW);
        let secondary_by_background = after(&[(seen(403, Core, Some(4000), Some(600), Some(30)), Background)], NOW);
        let mut by_text = Seen::new(403, Core);
        by_text.secondary_text = true;
        let secondary_text_background = after(&[(by_text.clone(), Background)], NOW);
        let secondary_text_first = after(&[(by_text, First)], NOW);
        // (what was seen, the caller, the quota it counts against, the answer)
        let table: Vec<(&str, &Limit, Class, Bucket, Option<(Source, i64)>)> = vec![
            ("nothing seen", &nothing, First, Core, None),
            ("nothing seen", &nothing, Background, Core, None),
            ("REST used up: the first kind waits for the reset", &core_used_up, First, Core, Some((Source::Exhausted(Core), NOW + 601))),
            ("REST used up: so does background", &core_used_up, Background, Core, Some((Source::Exhausted(Core), NOW + 601))),
            ("REST used up: GraphQL is another quota", &core_used_up, First, Graphql, None),
            ("REST used up: so is search", &core_used_up, Background, Search, None),
            ("REST used up, after the reset", &core_used_up, First, Core, None),
            ("REST at 18%: background keeps off", &core_low, Background, Core, Some((Source::Reserve(Core), NOW + 601))),
            ("REST at 18%: the first kind goes", &core_low, First, Core, None),
            ("REST at 20%: background goes", &core_enough, Background, Core, None),
            ("GraphQL used up: only GraphQL waits", &graphql_used_up, Background, Graphql, Some((Source::Exhausted(Graphql), NOW + 301))),
            ("GraphQL used up: REST goes", &graphql_used_up, First, Core, None),
            ("secondary limit that background caused, Retry-After 30: first waits 30 s", &secondary_by_background, First, Core, Some((Source::Secondary, NOW + 30))),
            ("secondary limit with Retry-After: background waits the same", &secondary_by_background, Background, Core, Some((Source::Secondary, NOW + 30))),
            ("secondary limit by text, caused by background: background backs off 60 s", &secondary_text_background, Background, Core, Some((Source::Secondary, NOW + 60))),
            ("secondary limit by text, caused by background: the first kind waits the base minute", &secondary_text_background, First, Core, Some((Source::Secondary, NOW + 60))),
            ("secondary limit by text, caused by the first kind: it waits the backoff too", &secondary_text_first, First, Core, Some((Source::Secondary, NOW + 60))),
        ];
        for (i, (what, l, class, bucket, want)) in table.into_iter().enumerate() {
            let now = if what.contains("after the reset") { NOW + 700 } else { NOW };
            assert_eq!(goes(l, class, bucket, now), want, "row {i}: {what}");
        }
    }

    #[test]
    fn background_never_empties_what_the_first_kind_needs() {
        // 5000 allowed, 1000 (20%) kept: background stops at 999 left, the first kind goes on to 0.
        for (left, background_waits) in [(5000, false), (1200, false), (1000, false), (999, true), (1, true)] {
            let l = after(&[(seen(200, Bucket::Core, Some(left), Some(1800), None), Class::Background)], NOW);
            assert_eq!(verdict(&l, Class::Background, Bucket::Core, NOW).is_some(), background_waits, "{left} left");
            assert!(verdict(&l, Class::First, Bucket::Core, NOW).is_none(), "{left} left: jobs still start");
        }
        let l = after(&[(seen(200, Bucket::Core, Some(0), Some(1800), None), Class::First)], NOW);
        assert_eq!(goes(&l, Class::First, Bucket::Core, NOW), Some((Source::Exhausted(Bucket::Core), NOW + 1801)));
    }

    #[test]
    fn background_work_that_the_reserve_turns_away_says_for_how_long_it_has_waited() {
        let l = &mut after(&[(seen(200, Bucket::Core, Some(900), Some(3000), None), Class::First)], NOW);
        assert_eq!(l.starved(NOW), None, "nobody asked yet");
        // Background asks, and is turned away: the wait counts from then on, across every later ask.
        assert!(l.gate(Class::Background, Bucket::Core, NOW + 10, &iso).0.is_some());
        assert_eq!(l.starved(NOW + 10), Some(0));
        assert!(l.gate(Class::Background, Bucket::Core, NOW + 910, &iso).0.is_some());
        assert_eq!(l.starved(NOW + 1810), Some(1800), "30 minutes with no background call through");
        // The first kind going through changes nothing for it; another quota that is plentiful is not the one it waits for.
        assert!(l.gate(Class::First, Bucket::Core, NOW + 1810, &iso).0.is_none());
        assert!(l.gate(Class::Background, Bucket::Graphql, NOW + 1810, &iso).0.is_none());
        assert_eq!(l.starved(NOW + 1810), Some(1800));
        // The allowance comes back (the reset passed): it is over, with or without another ask.
        assert_eq!(l.starved(NOW + 3100), None);
        // Held for another reason (used up) is not the reserve: the count is not started by it.
        let mut used_up = after(&[(seen(403, Bucket::Core, Some(0), Some(600), None), Class::First)], NOW);
        assert!(used_up.gate(Class::Background, Bucket::Core, NOW + 1, &iso).0.is_some());
        assert_eq!(used_up.starved(NOW + 100), None);
        // A call that goes ends it, and the next turn away starts a new count.
        let mut again = after(&[(seen(200, Bucket::Core, Some(900), Some(3000), None), Class::First)], NOW);
        assert!(again.gate(Class::Background, Bucket::Core, NOW, &iso).0.is_some());
        again.observe(&seen(200, Bucket::Core, Some(2000), Some(3000), None), Class::First, WALL, NOW + 100);
        assert!(again.gate(Class::Background, Bucket::Core, NOW + 100, &iso).0.is_none());
        again.observe(&seen(200, Bucket::Core, Some(800), Some(3000), None), Class::First, WALL, NOW + 200);
        assert!(again.gate(Class::Background, Bucket::Core, NOW + 200, &iso).0.is_some());
        assert_eq!(again.starved(NOW + 260), Some(60), "counted from the new turn away, not the old one");
    }

    #[test]
    fn the_wait_is_never_longer_than_an_hour_whatever_the_clock_says() {
        // GitHub's reset a day ahead (a clock set far back, or a wrong header): an hour at most.
        let l = after(&[(seen(403, Bucket::Core, Some(0), Some(86_400), None), Class::First)], NOW);
        assert_eq!(goes(&l, Class::First, Bucket::Core, NOW), Some((Source::Exhausted(Bucket::Core), NOW + MAX_WAIT_SECS + 1)));
        // A reset in the past (a clock set forward): no wait is made of it.
        let past = after(&[(seen(200, Bucket::Core, Some(0), Some(-500), None), Class::First)], NOW);
        assert_eq!(goes(&past, Class::First, Bucket::Core, NOW), None);
        // Refused with nothing left and a time already past: the minute GitHub asks.
        let refused = after(&[(seen(403, Bucket::Core, Some(0), Some(-500), None), Class::First)], NOW);
        assert_eq!(goes(&refused, Class::First, Bucket::Core, NOW), Some((Source::Exhausted(Bucket::Core), NOW + SECONDARY_BASE_SECS + 1)));
        // Retry-After is held to the hour as well.
        let huge = after(&[(seen(429, Bucket::Core, None, None, Some(1_000_000)), Class::First)], NOW);
        assert_eq!(goes(&huge, Class::First, Bucket::Core, NOW), Some((Source::Secondary, NOW + MAX_WAIT_SECS)));
        // The deadline is on the process clock: the wall clock set back after it was seen changes nothing.
        assert_eq!(deadline(WALL + 100, WALL, NOW), NOW + 100);
        assert_eq!(deadline(WALL + 100, WALL - 50_000, NOW), NOW + MAX_WAIT_SECS);
        assert_eq!(deadline(WALL - 5, WALL, NOW), NOW - 1);
    }

    #[test]
    fn secondary_limits_that_name_no_time_double_each_time_in_a_row() {
        let mut l = Limit::default();
        let mut now = NOW;
        let mut text = Seen::new(403, Bucket::Core);
        text.secondary_text = true;
        let mut waits = Vec::new();
        for _ in 0..9 {
            l.observe(&text, Class::Background, WALL, now);
            let until = verdict(&l, Class::Background, Bucket::Core, now).unwrap().until;
            waits.push(until - now);
            now = until;
        }
        assert_eq!(waits, vec![60, 120, 240, 480, 960, 1920, 3660, 3660, 3660]);
        // Background work caused them all: the first kind never waited more than the minute GitHub asks.
        assert_eq!(verdict(&l, Class::First, Bucket::Core, now - 3660).map(|w| w.until - (now - 3660)), Some(60));
        // One good answer after the wait: the next limit starts at a minute again.
        l.observe(&Seen::new(200, Bucket::Core), Class::Background, WALL, now);
        l.observe(&text, Class::Background, WALL, now);
        assert_eq!(verdict(&l, Class::Background, Bucket::Core, now).unwrap().until - now, 60);
    }

    #[test]
    fn what_is_not_a_limit_goes_on() {
        let mut l = Limit::default();
        l.observe(&seen(200, Bucket::Core, Some(4999), Some(600), None), Class::First, WALL, NOW);
        l.observe(&seen(404, Bucket::Core, Some(4990), Some(600), Some(30)), Class::First, WALL, NOW);
        l.observe(&Seen::new(403, Bucket::Core), Class::First, WALL, NOW);
        l.observe(&Seen::new(500, Bucket::Core), Class::Background, WALL, NOW);
        for class in [Class::First, Class::Background] {
            assert_eq!(verdict(&l, class, Bucket::Core, NOW), None, "{class:?}");
        }
    }

    #[test]
    fn a_wait_is_said_once_for_each_kind_and_its_end_once() {
        let mut l = after(&[(seen(403, Bucket::Core, Some(0), Some(100), None), Class::First)], NOW);
        let (w, said) = l.gate(Class::First, Bucket::Core, NOW + 1, &iso);
        assert!(w.is_some() && said.len() == 1 && said[0].contains("used up") && said[0].contains("t5101"), "{said:?}");
        let (_, again) = l.gate(Class::First, Bucket::Core, NOW + 2, &iso);
        assert!(again.is_empty(), "said once: {again:?}");
        let (_, other) = l.gate(Class::Background, Bucket::Core, NOW + 3, &iso);
        assert_eq!(other.len(), 1, "background is another caller: {other:?}");
        assert!(other[0].contains("background work"), "{other:?}");
        // After the reset: each ends, and is said to, once.
        let (w, over) = l.gate(Class::First, Bucket::Core, NOW + 200, &iso);
        assert!(w.is_none() && over.len() == 2 && over.iter().all(|l| l.starts_with("rate limit over")), "{over:?}");
        assert!(l.gate(Class::First, Bucket::Core, NOW + 201, &iso).1.is_empty());
    }

    #[test]
    fn the_overview_says_who_is_held_and_why() {
        let l = after(&[(seen(200, Bucket::Core, Some(500), Some(600), None), Class::Background)], NOW);
        let why = l.why(NOW, &iso);
        assert_eq!(why.len(), 1, "{why:?}");
        assert!(why[0].contains("500 of 5000 REST requests are left") && why[0].contains("background work") && why[0].contains("t5601"), "{why:?}");
        assert_eq!(l.why_first(NOW, &iso), None, "jobs are not held");
        let gone = after(&[(seen(403, Bucket::Core, Some(0), Some(600), None), Class::First)], NOW);
        assert!(gone.why_first(NOW, &iso).unwrap().contains("used up"));
        assert!(Limit::default().why(NOW, &iso).is_empty());
    }

    #[test]
    fn a_quota_is_named_by_what_github_says_and_by_the_path_before_it_does() {
        assert_eq!(Bucket::of_resource("graphql"), Bucket::Graphql);
        assert_eq!(Bucket::of_resource("code_search"), Bucket::Search);
        assert_eq!(Bucket::of_resource("integration_manifest"), Bucket::Other);
        assert_eq!(Bucket::of_path("/graphql"), Bucket::Graphql);
        assert_eq!(Bucket::of_path("/search/code?q=x"), Bucket::Search);
        assert_eq!(Bucket::of_path("/repos/o/r/actions/runs"), Bucket::Core);
    }
}
