//! One bad item does not stop a whole part. A part works through items: the queued jobs it plans, the
//! jobs it starts, the jobs it checks against their limits, the events it handles. A panic that is
//! tied to one of them sets that one aside: counted, named in the log once (then the third time and
//! every hundredth), and the item is not tried again before its own wait is over (1, 2, 4 ... minutes,
//! at most 30), while the rest of the part goes on and the part itself is not counted as failed. The wait
//! of the part (`contain.rs`) is for a panic that no item is to blame for.
//!
//! An event is handled once and never skipped, since what it says is not said again (the end of a
//! job): its panic is counted for its item all the same, and the next event of that item is handled.
//!
//! The table is bounded (`MAX_ITEMS`, the one that failed longest ago goes first) and an entry that
//! has had no panic for `EVENT_QUIET_SECS`, or whose item went well, is dropped. The one that goes first keeps
//! what makes its wait (its streak and the end of its wait) in a small second table (`MAX_TOMBS`), so that a
//! flood of other items does not give it a clean start: it is not due at once and its next panic is its
//! next one in a row.

use super::contain::{caught, skip_secs, worth_a_line, Concern, Panic, EVENT_QUIET_SECS};
use super::*;

/// The most items kept as set aside at once, so a flood of bad ones cannot grow the table.
pub(super) const MAX_ITEMS: usize = 64;
/// The most items that went out of that table with their streak and wait kept.
pub(super) const MAX_TOMBS: usize = 512;

/// The faults of a part are counted over this long (for what is told to a person), whichever items they were of.
pub(super) const DAY_SECS: u64 = 86_400;
/// The most faults kept per part for that count.
const MAX_DAY_FAULTS: usize = 64;

/// What an item that went out of the table keeps: the streak of its panics, the end of its wait, and when it last failed.
#[derive(Clone, Copy, Debug, PartialEq)]
struct Tomb {
    streak: u32,
    until: u64,
    last_mono: u64,
}

/// What one item set aside has had go wrong.
#[derive(Clone, Debug, Default, PartialEq)]
pub(super) struct Aside {
    /// Panics of this item, all told.
    pub(super) failures: u32,
    /// Panics since it last went well; sets the length of its wait.
    pub(super) streak: u32,
    pub(super) last: String,
    pub(super) at: String,
    /// How many panics in a row said the same thing in the same place.
    pub(super) same: u32,
    /// Seconds since 1970.
    pub(super) when: u64,
    /// Not tried before this (monotonic seconds).
    pub(super) until: u64,
    pub(super) last_mono: u64,
}

impl Aside {
    fn failed(&mut self, p: Panic, wall: u64, at_mono: u64) {
        self.failures += 1;
        self.streak += 1;
        self.same = if self.failures > 1 && self.last == p.message && self.at == p.at { self.same + 1 } else { 1 };
        self.last = p.message;
        self.at = p.at;
        self.when = wall;
        self.last_mono = at_mono;
        self.until = at_mono + skip_secs(self.streak);
    }
}

/// The items set aside, by part and name (`job 12`, `repo o/a`).
#[derive(Default)]
pub(super) struct Items {
    map: BTreeMap<(&'static str, String), Aside>,
    tombs: BTreeMap<(&'static str, String), Tomb>,
    /// When each part's items panicked in the last day: (seconds since 1970, the item, what it said).
    day: BTreeMap<&'static str, VecDeque<(u64, String, String)>>,
}

impl Items {
    pub(super) fn due(&self, c: Concern, item: &str, at_mono: u64) -> bool {
        let key = (c.name(), item.to_string());
        match (self.map.get(&key), self.tombs.get(&key)) {
            (Some(a), _) => at_mono >= a.until,
            (None, Some(t)) => at_mono >= t.until,
            (None, None) => true,
        }
    }

    /// Whether an item that went out of the table is still remembered.
    #[cfg(test)]
    pub(super) fn remembered(&self, c: Concern, item: &str) -> bool {
        self.tombs.contains_key(&(c.name(), item.to_string()))
    }

    pub(super) fn get(&self, c: Concern, item: &str) -> Option<&Aside> {
        self.map.get(&(c.name(), item.to_string()))
    }

    /// The names of the items of `c` that wait now.
    #[cfg(test)]
    pub(super) fn waiting(&self, c: Concern, at_mono: u64) -> Vec<&str> {
        self.map.iter().filter(|((p, _), a)| *p == c.name() && at_mono < a.until).map(|((_, n), _)| n.as_str()).collect()
    }

    #[cfg(test)]
    pub(super) fn len(&self) -> usize {
        self.map.len()
    }

    /// A panic of `item`. Returns its record and whether the log says it now.
    pub(super) fn failed(&mut self, c: Concern, item: &str, p: Panic, wall: u64, at_mono: u64) -> (Aside, bool) {
        let key = (c.name(), item.to_string());
        let h = self.day.entry(c.name()).or_default();
        while h.front().is_some_and(|(t, _, _)| wall.saturating_sub(*t) >= DAY_SECS) || h.len() >= MAX_DAY_FAULTS {
            h.pop_front();
        }
        h.push_back((wall, item.to_string(), p.message.clone()));
        if !self.map.contains_key(&key) && self.map.len() >= MAX_ITEMS {
            if let Some(oldest) = self.map.iter().min_by_key(|(_, a)| a.last_mono).map(|(k, _)| k.clone()) {
                if let Some(a) = self.map.remove(&oldest) {
                    self.bury(oldest, Tomb { streak: a.streak, until: a.until, last_mono: a.last_mono });
                }
            }
        }
        // What it kept when it went out of the table is taken up again.
        let kept = self.tombs.remove(&key);
        let a = self.map.entry(key).or_insert_with(|| Aside { streak: kept.map(|t| t.streak).unwrap_or(0), ..Aside::default() });
        a.failed(p, wall, at_mono);
        (a.clone(), worth_a_line(a.same))
    }

    /// Tests: the wait of the item is over.
    #[cfg(test)]
    pub(super) fn expire(&mut self, c: Concern, item: &str) {
        if let Some(a) = self.map.get_mut(&(c.name(), item.to_string())) {
            a.until = 0;
        }
    }

    /// The item went well: it is no longer set aside.
    pub(super) fn went_well(&mut self, c: Concern, item: &str) {
        let key = (c.name(), item.to_string());
        self.map.remove(&key);
        self.tombs.remove(&key);
    }

    fn bury(&mut self, key: (&'static str, String), t: Tomb) {
        if !self.tombs.contains_key(&key) && self.tombs.len() >= MAX_TOMBS {
            if let Some(oldest) = self.tombs.iter().min_by_key(|(_, t)| t.last_mono).map(|(k, _)| k.clone()) {
                self.tombs.remove(&oldest);
            }
        }
        self.tombs.insert(key, t);
    }

    /// Entries that had no panic for the quiet time are dropped (their item is gone or went well unseen).
    pub(super) fn forget_quiet(&mut self, at_mono: u64) {
        self.map.retain(|_, a| at_mono.saturating_sub(a.last_mono) < EVENT_QUIET_SECS);
        self.tombs.retain(|_, t| at_mono.saturating_sub(t.last_mono) < EVENT_QUIET_SECS);
    }

    /// What `status.json` says of each part whose items panicked in the last day, however many different items and whether or not
    /// they are still in the table: how many times, and the last (`attend.rs` tells a person from three).
    pub(super) fn day_report(&self, at_wall: u64) -> Vec<serde_json::Value> {
        self.day
            .iter()
            .filter_map(|(part, h)| {
                let recent: Vec<&(u64, String, String)> = h.iter().filter(|(t, _, _)| at_wall.saturating_sub(*t) < DAY_SECS).collect();
                let (t, item, last) = recent.last()?;
                Some(serde_json::json!({"part": part, "count": recent.len(), "item": item, "last": last, "at": fmt_iso(*t)}))
            })
            .collect()
    }

    /// What `status.json` says: every item that is set aside.
    pub(super) fn report(&self, at_mono: u64) -> Vec<serde_json::Value> {
        self.map
            .iter()
            .map(|((part, item), a)| serde_json::json!({"part": part, "item": item, "failures": a.failures, "streak": a.streak, "last": a.last, "where": a.at, "at": fmt_iso(a.when), "skipped_for_secs": a.until.saturating_sub(at_mono)}))
            .collect()
    }
}

/// What came of planning a queue of jobs whose plan can panic.
pub(super) enum Planned<T> {
    /// The plan of all of them.
    Whole(T),
    /// The jobs `bad` (by id) panic in the plan on their own; `value` is the plan of the others.
    Apart { value: T, bad: Vec<(u64, Panic)> },
    /// The panic is no job's: none panics alone, the others panic together, or finding them took more than `MAX_PLAN_PROBES` plans.
    Failed(Panic),
}

/// The most plans made to find the jobs that panic in one: a plan that is bad for so many jobs is a fault of the plan.
pub(super) const MAX_PLAN_PROBES: usize = 2048;

/// The jobs of `queue` that panic in the plan on their own, found by halving: a half that plans well is not looked at further, so the
/// plans made are about as many as the bad jobs times the depth of the queue, however many jobs are bad. `Err(p)`: more than `left`
/// plans would be needed (`p` is the panic of the whole).
fn find_bad<T>(queue: &[QueuedJob], whole: &Panic, left: &mut usize, plan: &impl Fn(&[QueuedJob]) -> Result<T, Panic>, out: &mut Vec<(u64, Panic)>) -> Result<(), Panic> {
    if queue.len() == 1 {
        out.push((queue[0].job_id, whole.clone()));
        return Ok(());
    }
    let (a, b) = queue.split_at(queue.len() / 2);
    for half in [a, b] {
        if *left == 0 {
            return Err(whole.clone());
        }
        *left -= 1;
        if let Err(p) = plan(half) {
            find_bad(half, &p, left, plan, out)?;
        }
    }
    Ok(())
}

/// `plan` over `queue`, and when it panics, the jobs that panic in it on their own are found (by halving, however many they are) and
/// the rest is planned: a matrix of nine bad jobs sets aside the nine and the others go on.
pub(super) fn plan_apart<T>(queue: &[QueuedJob], plan: impl Fn(&[QueuedJob]) -> Result<T, Panic>) -> Planned<T> {
    let whole = match plan(queue) {
        Ok(v) => return Planned::Whole(v),
        Err(p) => p,
    };
    let (mut bad, mut left) = (Vec::new(), MAX_PLAN_PROBES);
    if let Err(p) = find_bad(queue, &whole, &mut left, &plan, &mut bad) {
        return Planned::Failed(p);
    }
    if bad.is_empty() {
        return Planned::Failed(whole);
    }
    let rest: Vec<QueuedJob> = queue.iter().filter(|j| !bad.iter().any(|(id, _)| *id == j.job_id)).cloned().collect();
    match plan(&rest) {
        Ok(value) => Planned::Apart { value, bad },
        Err(p) => Planned::Failed(p),
    }
}

/// What a queued job is, for what is set aside by name (and what a person reads of it): its repository, workflow file and job name,
/// as the pool sizes it (`peaks::job_key`), and not its place in a scale set (`idx * 1000 + i` is a position: another job takes it
/// when this one is gone). A job whose workflow is not known is named by its repository and its scale set.
pub(super) fn job_item(q: &QueuedJob) -> String {
    let parts: Vec<&str> = q.size_key.splitn(4, '|').collect();
    match parts.as_slice() {
        ["job", repo, workflow, name] if !repo.is_empty() && !name.is_empty() => format!("{repo} {workflow} / {name}"),
        _ => format!("{} ({})", q.repo, q.name),
    }
}

impl Pool {
    /// One piece of work for `item` of part `c`, as `guard` does it for a part: not at all while the item waits,
    /// and a panic in it sets the item aside and nothing else. `None`: it did not run or it panicked.
    pub(super) fn guard_item<T>(&mut self, c: Concern, item: &str, f: impl FnOnce(&mut Pool) -> T) -> Option<T> {
        if !self.contain.items.due(c, item, mono()) {
            return None;
        }
        let before = self.contain.items.get(c, item).map(|a| a.failures);
        match caught(|| f(&mut *self)) {
            Ok(v) => {
                // A fault of this very item that `f` counted on its own way is not undone by `f` coming back.
                if self.contain.items.get(c, item).map(|a| a.failures) == before {
                    self.contain.items.went_well(c, item);
                }
                Some(v)
            }
            Err(p) => {
                self.fault_item(c, item, p);
                None
            }
        }
    }

    /// What arrives for `item`, handled whatever the item's record says: it is not asked for again, so it is
    /// never skipped. A panic in it is counted for the item.
    pub(super) fn contained_item(&mut self, c: Concern, item: &str, f: impl FnOnce(&mut Pool)) {
        let before = self.contain.items.get(c, item).map(|a| a.failures);
        match caught(|| f(&mut *self)) {
            Ok(()) => {
                // A fault of this very item that the handler counted on its own way (a watcher that failed) stays.
                if self.contain.items.get(c, item).map(|a| a.failures) == before {
                    self.contain.items.went_well(c, item);
                }
            }
            Err(p) => {
                self.fault_item(c, item, p);
            }
        }
    }

    /// A panic tied to `item`: said once (and the third time, and every hundredth), counted, the item set aside for its own wait.
    /// The part is not marked as failed. True when the log said it.
    pub(super) fn fault_item(&mut self, c: Concern, item: &str, p: Panic) -> bool {
        let (a, said) = self.contain.items.failed(c, item, p, now(), mono());
        if said {
            log!("contain: the {} part set {item} aside: panicked at {}: {} | failure {} ({} in a row, the same {} times); it is not tried again for {}s and the rest of the part goes on", c.name(), if a.at.is_empty() { "?" } else { &a.at }, a.last, a.failures, a.streak, a.same, a.until.saturating_sub(mono()));
        }
        said
    }

    /// What a job that waits for a set-aside says it waits for.
    pub(super) fn aside_note(&self, c: Concern, item: &str) -> Option<String> {
        let a = self.contain.items.get(c, item).filter(|a| mono() < a.until)?;
        Some(format!("set aside after an error of the pool ({}): tried again in {} s", a.last, a.until.saturating_sub(mono())))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn p(m: &str) -> Panic {
        Panic { message: m.into(), at: "a.rs:1".into() }
    }

    #[test]
    fn an_item_waits_on_its_own_a_minute_then_two_and_the_others_do_not() {
        let mut t = Items::default();
        assert!(t.due(Concern::Launch, "job 1", 0));
        let (a, said) = t.failed(Concern::Launch, "job 1", p("x"), 1_800_000_000, 100);
        assert_eq!((a.streak, a.until, said), (1, 160, true));
        assert!(!t.due(Concern::Launch, "job 1", 159) && t.due(Concern::Launch, "job 1", 160));
        assert!(t.due(Concern::Launch, "job 2", 100), "another item is not held by it");
        assert!(t.due(Concern::Limits, "job 1", 100), "nor the same name in another part");
        let (a, said) = t.failed(Concern::Launch, "job 1", p("x"), 1_800_000_100, 200);
        assert_eq!((a.streak, a.until, a.same, said), (2, 320, 2, false), "the second identical one is not said again");
        let (_, said) = t.failed(Concern::Launch, "job 1", p("x"), 1_800_000_200, 400);
        assert!(said, "the third is");
        assert_eq!(t.waiting(Concern::Launch, 401), vec!["job 1"]);
        t.went_well(Concern::Launch, "job 1");
        assert!(t.due(Concern::Launch, "job 1", 0) && t.len() == 0);
    }

    fn job(id: u64) -> QueuedJob {
        QueuedJob { repo: "o/a".into(), job_id: id, name: format!("j{id}"), labels: vec!["cp".into()], queued_at: 1, outside: false, urgent: false, size_key: String::new() }
    }

    /// A plan that panics for the jobs `poison` and lists the ids of the others.
    fn plan_of(poison: &'static [u64]) -> impl Fn(&[QueuedJob]) -> Result<Vec<u64>, Panic> {
        move |q| {
            super::super::contain::install_hook();
            caught(|| {
                if let Some(j) = q.iter().find(|j| poison.contains(&j.job_id)) {
                    panic!("job {} has no class", j.job_id)
                }
                q.iter().map(|j| j.job_id).collect()
            })
        }
    }

    #[test]
    fn a_job_that_panics_in_the_plan_is_set_aside_and_the_others_are_planned() {
        let q: Vec<QueuedJob> = (1..=6).map(job).collect();
        // Before: the panic ended the plan of the whole queue, and with it the starts of every job in it.
        let Planned::Apart { value, bad } = plan_apart(&q, plan_of(&[3, 5])) else { panic!("not apart") };
        assert_eq!(value, vec![1, 2, 4, 6]);
        assert_eq!(bad.iter().map(|(id, p)| (*id, p.message.as_str())).collect::<Vec<_>>(), vec![(3, "job 3 has no class"), (5, "job 5 has no class")]);
        assert!(matches!(plan_apart(&q, plan_of(&[])), Planned::Whole(v) if v == vec![1, 2, 3, 4, 5, 6]));
    }

    #[test]
    fn a_matrix_of_nine_bad_jobs_sets_aside_the_nine_and_the_others_are_planned() {
        let q: Vec<QueuedJob> = (1..=14).map(job).collect();
        // Before: more than eight bad jobs were taken for a fault of the plan, and the whole part waited with the five healthy jobs in it.
        let Planned::Apart { value, bad } = plan_apart(&q, plan_of(&[1, 2, 3, 4, 5, 6, 7, 8, 9])) else { panic!("not apart") };
        assert_eq!(value, vec![10, 11, 12, 13, 14]);
        assert_eq!(bad.iter().map(|(id, _)| *id).collect::<Vec<_>>(), (1..=9).collect::<Vec<_>>());
    }

    #[test]
    fn the_bad_jobs_are_found_in_about_as_many_plans_as_they_are_times_the_depth_of_the_queue() {
        let q: Vec<QueuedJob> = (1..=2000).map(job).collect();
        let calls = std::cell::Cell::new(0usize);
        let inner = plan_of(&[77, 1500]);
        let counted = |q: &[QueuedJob]| {
            calls.set(calls.get() + 1);
            inner(q)
        };
        let Planned::Apart { value, bad } = plan_apart(&q, counted) else { panic!("not apart") };
        assert_eq!((value.len(), bad.len()), (1998, 2));
        assert!(calls.get() < 2 * 2 * 12 + 4, "{} plans for two bad jobs among 2000 (one each alone would have been 2000)", calls.get());
        // A plan that is bad for every job is the plan's fault, found without 2000 plans of 2000 jobs.
        let all: &'static [u64] = Box::leak((1..=2000).collect::<Vec<u64>>().into_boxed_slice());
        let n = std::cell::Cell::new(0usize);
        let inner = plan_of(all);
        let counted = |q: &[QueuedJob]| {
            n.set(n.get() + 1);
            inner(q)
        };
        assert!(matches!(plan_apart(&q, counted), Planned::Failed(_)));
        assert!(n.get() <= MAX_PLAN_PROBES + 3, "{}", n.get());
    }

    #[test]
    fn a_panic_no_job_is_to_blame_for_is_the_plans_and_not_the_jobs() {
        let q: Vec<QueuedJob> = (1..=6).map(job).collect();
        // Every job panics alone: more than the most that are set aside, so it is the plan's fault.
        // Only the whole panics: no job alone does.
        let combined = |q: &[QueuedJob]| caught(|| if q.len() > 2 { panic!("too many to plan") } else { q.len() });
        assert!(matches!(plan_apart(&q, combined), Planned::Failed(p) if p.message == "too many to plan"));
        // The others panic together once the first is out of the way.
        let late = |q: &[QueuedJob]| caught(|| if q.len() > 3 || (q.len() == 1 && q[0].job_id == 2) { panic!("{}", q.len()) } else { q.len() });
        assert!(matches!(plan_apart(&q, late), Planned::Failed(_)));
    }

    #[test]
    fn a_queued_job_is_named_by_what_it_is_and_not_by_its_place_in_a_scale_set() {
        let mut a = job(3001);
        a.size_key = crate::peaks::job_key("o/a", ".github/workflows/ci.yml", "scan");
        let mut b = job(3001);
        b.size_key = crate::peaks::job_key("o/a", ".github/workflows/ci.yml", "build");
        assert_eq!(job_item(&a), "o/a .github/workflows/ci.yml / scan");
        assert_ne!(job_item(&a), job_item(&b), "the same place, another job");
        let mut moved = a.clone();
        moved.job_id = 3004;
        assert_eq!(job_item(&a), job_item(&moved), "the same job at another place");
        assert_eq!(job_item(&job(5)), "o/a (j5)", "a job whose workflow is not known is named by its scale set");
    }

    #[test]
    fn what_is_set_aside_for_one_job_does_not_hold_another_that_takes_its_place_in_the_set() {
        use crate::prog::fake::{always, Answer};
        contain::install_hook();
        let (mut pool, dir) = test_pool("aside-identity");
        let _g = always(crate::prog::Prog::Gh, Answer::fail(1, "no token"));
        pool.guest.ok = true;
        let named = |name: &str| QueuedJob { labels: vec!["self-hosted".into()], size_key: crate::peaks::job_key("o/a", "ci.yml", name), ..job(3001) };
        let (scan, build) = (named("scan"), named("build"));
        pool.fault_item(Concern::Launch, &job_item(&scan), p("a job with no class"));
        // The scan is gone and `build` is at the same place (3001) in the scale set. Before: items were "job 3001" and it waited, up to 30 minutes.
        pool.plan_and_launch(&[build.clone()], &HashSet::new(), true);
        assert_eq!(pool.admit.seq, 1, "its runner was asked for: {:?}", pool.admit.waits);
        pool.plan_and_launch(&[scan.clone()], &HashSet::new(), true);
        assert_eq!(pool.admit.seq, 1, "the scan itself still waits");
        assert!(pool.admit.waits[&3001].contains("set aside"), "{:?}", pool.admit.waits);
        // And what a person reads names the job.
        let r = pool.contain.items.report(mono());
        assert_eq!(r[0]["item"], "o/a ci.yml / scan");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn an_item_that_went_out_of_the_table_keeps_its_streak_and_is_not_due_at_once() {
        let mut t = Items::default();
        t.failed(Concern::Launch, "a", p("x"), 1, 100);
        t.failed(Concern::Launch, "a", p("x"), 1, 200);
        let until = t.get(Concern::Launch, "a").unwrap().until;
        for i in 0..MAX_ITEMS as u64 {
            t.failed(Concern::Launch, &format!("n{i}"), p("y"), 1, 300 + i);
        }
        assert!(t.get(Concern::Launch, "a").is_none() && t.remembered(Concern::Launch, "a"), "the oldest went out of the table, and is remembered");
        // Before: it had a clean start: due at once, and its next panic was its first.
        assert!(!t.due(Concern::Launch, "a", until - 1) && t.due(Concern::Launch, "a", until));
        let (a, _) = t.failed(Concern::Launch, "a", p("x"), 1, until + 1);
        assert_eq!(a.streak, 3, "its streak went on");
        assert!(!t.remembered(Concern::Launch, "a"));
        // Quiet for long enough: forgotten for good; and an item that went well is not remembered.
        t.forget_quiet(300 + MAX_ITEMS as u64 + EVENT_QUIET_SECS + 5000);
        assert_eq!(t.len(), 0);
        t.failed(Concern::Launch, "b", p("x"), 1, 100);
        t.went_well(Concern::Launch, "b");
        assert!(!t.remembered(Concern::Launch, "b"));
    }

    #[test]
    fn a_panic_in_one_item_sets_it_aside_and_neither_stops_the_part_nor_counts_the_part_as_failed() {
        contain::install_hook();
        let (mut pool, dir) = test_pool("aside");
        let mut done = Vec::new();
        for id in [1u64, 2, 3] {
            // Before: a panic in the start of job 2 ended the whole pass of the part, so job 3 was not started either, and the part waited.
            pool.guard_item(Concern::Launch, &format!("job {id}"), |_| {
                if id == 2 {
                    panic!("no jit config for job 2")
                }
                done.push(id)
            });
        }
        assert_eq!(done, vec![1, 3], "the ones behind it went on");
        let f = pool.contain.of(Concern::Launch);
        assert_eq!((f.failures, f.streak, f.due(mono())), (0, 0, true), "the part is not failed and not left alone");
        let a = pool.contain.items.get(Concern::Launch, "job 2").unwrap();
        assert_eq!((a.failures, a.streak, a.last.as_str()), (1, 1, "no jit config for job 2"));
        assert!(a.at.contains("aside.rs:"), "{a:?}");
        // The item has its own wait: it is not tried before it is over, the others are.
        let mut again = false;
        assert_eq!(pool.guard_item(Concern::Launch, "job 2", |_| again = true), None);
        assert!(!again);
        assert!(pool.aside_note(Concern::Launch, "job 2").unwrap().contains("no jit config for job 2"));
        assert!(pool.aside_note(Concern::Launch, "job 3").is_none());
        // Its next failure waits longer; a pass of the part that ran is clean whatever the item did.
        pool.contain.items.expire(Concern::Launch, "job 2");
        assert_eq!(pool.guard_item(Concern::Launch, "job 2", |_| -> u8 { panic!("no jit config for job 2") }), None);
        assert_eq!(pool.contain.items.get(Concern::Launch, "job 2").map(|a| a.streak), Some(2));
        pool.guard(Concern::Launch, |_| ());
        pool.settle_pass();
        assert_eq!(pool.contain.of(Concern::Launch).streak, 0);
        // What status says, and the item going well when it is tried again after its wait.
        assert_eq!(pool.contain.items.report(mono()).len(), 1);
        pool.contain.items.expire(Concern::Launch, "job 2");
        assert_eq!(pool.guard_item(Concern::Launch, "job 2", |_| 5), Some(5));
        assert!(pool.contain.items.get(Concern::Launch, "job 2").is_none(), "it went well: no longer aside");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn an_event_that_panics_is_counted_for_what_it_is_about_and_the_next_one_of_it_is_handled_all_the_same() {
        contain::install_hook();
        let (mut pool, dir) = test_pool("aside-event");
        let mut handled = Vec::new();
        for (what, boom) in [("job 7", true), ("job 8", false), ("job 7", true), ("job 7", false)] {
            pool.contained_item(Concern::Ends, what, |_| {
                if boom {
                    panic!("an end nobody expected")
                }
                handled.push(what)
            });
            if what == "job 7" && boom {
                assert!(!pool.contain.items.due(Concern::Ends, "job 7", mono()), "its record has a wait");
            }
        }
        assert_eq!(handled, vec!["job 8", "job 7"], "an event is never skipped for the wait of its item: it is not said again");
        assert!(pool.contain.items.get(Concern::Ends, "job 7").is_none(), "handled well at last: no longer aside");
        let f = pool.contain.of(Concern::Ends);
        assert_eq!((f.failures, f.streak), (0, 0), "no part-wide fault for events that are about an item");
        // The real event path names the item.
        assert_eq!(item_of(&Event::Exit { id: 7, code: 0, end: None, tail: Vec::new(), tests: None, refusal: None, failed: None }), "job 7");
        assert_eq!(item_of(&Event::Need { id: 7, used_mb: 1 }), "job 7");
        assert_eq!(item_of(&Event::Offered { repo: "o/a".into() }), "repo o/a");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_table_is_bounded_and_forgets_what_was_quiet() {
        let mut t = Items::default();
        for i in 0..(MAX_ITEMS + 10) as u64 {
            t.failed(Concern::Launch, &format!("job {i}"), p("x"), 1, 100 + i);
        }
        assert_eq!(t.len(), MAX_ITEMS);
        assert!(t.get(Concern::Launch, "job 0").is_none() && t.get(Concern::Launch, &format!("job {}", MAX_ITEMS + 9)).is_some(), "the one that failed longest ago went first");
        t.forget_quiet(100 + (MAX_ITEMS as u64 + 9) + EVENT_QUIET_SECS - 1);
        assert_eq!(t.len(), 1, "only the last one is within the quiet time");
        t.forget_quiet(100 + (MAX_ITEMS as u64 + 9) + EVENT_QUIET_SECS);
        assert_eq!(t.len(), 0);
    }

    #[test]
    fn what_status_says_of_an_item() {
        let mut t = Items::default();
        t.failed(Concern::Limits, "job 7", p("no start"), 1_800_000_000, 100);
        let r = t.report(110);
        assert_eq!(r.len(), 1);
        assert_eq!((r[0]["part"].as_str(), r[0]["item"].as_str(), r[0]["streak"].as_u64(), r[0]["skipped_for_secs"].as_u64(), r[0]["last"].as_str()), (Some("limits"), Some("job 7"), Some(1), Some(50), Some("no start")));
    }
}
