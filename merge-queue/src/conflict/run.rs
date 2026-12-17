//! One pass over the conflicts of a repository: what to do with an attempt made while a batch was
//! built, and the scan that merges the base branch into the conflicting pull requests that carry
//! the queue's label. All of GitHub is behind `Port`, so the passes run in the tests on a fake.
use super::activity::{record, Seen, Settled};
use super::eligible::{can_push, due, Facts, Mergeable, Tried};
use super::memory::{backoff, Failure, Looked, Memory, Owed, Sent, MAX_TRIES};
use super::report::{check_text, comments, interrupted, Attempt, Outcome, Say, Text};
use super::tree::{commit_plan, plan_merge, Caps, Objects, Planned};
use super::{code, Lands};
use queue_settings::{Resolver, UpdateMethod};
use std::collections::{BTreeMap, BTreeSet};

/// An open pull request that carries the queue's label, as the scan is given it: the labelled set
/// is an argument of the scan (`Run::scan`), made from the pass's shared list of labelled pull
/// requests (`core::Labelled`, read once per repository per pass for the whole queue) and the
/// repository's own facts (`gh::conflict_io::listing`). `mergeable` is not in that list: the pass
/// asks for it (`Port::mergeable`), only for the pull requests it is about to work on.
#[derive(Clone, Debug)]
pub struct Open {
    pub number: u64,
    pub head: String,
    /// The branch it is to be merged into, as the queue spells its own base when it is that branch.
    pub base: String,
    /// Every label it carries (the whole list: a pull request with more labels than a page holds is
    /// not given with the first page of them).
    pub labels: Vec<String>,
    /// The branch the pull request is from, and the repository it lives in (`owner/name`).
    pub head_ref: String,
    pub head_repo: String,
    pub facts: Facts,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Pushed {
    Done,
    /// The branch moved in the meantime (it is no longer at the commit the merge was made on).
    Moved,
    /// The queue's own rules hold the pull request back at the last look, right before the branch was
    /// updated (a pause or a freeze made while the merge was being made): nothing was pushed.
    Held(String),
    Refused(String),
}

/// What a pass needs of GitHub: the objects, the pull requests, and where to write.
pub trait Port: Objects {
    fn base_sha(&mut self) -> Result<String, String>;
    /// Why the queue may not write to the head branch of a pull request: branch protection or a
    /// ruleset applies to it, or what applies could not be read. None: nothing guards it.
    fn guarded(&mut self, pr: &Open) -> Result<Option<String>, String>;
    /// Whether a workflow run of the commit has not ended (Some(true)), all have (Some(false)), or
    /// none has been seen (None).
    fn running(&mut self, sha: &str) -> Result<Option<bool>, String>;
    fn push(&mut self, pr: &Open, commit: &str) -> Result<Pushed, String>;
    /// The check on a commit (a commit status where checks are refused). `replace`: the id of an
    /// earlier check on the same commit, finished by this one. Gives the id of the check written.
    fn check(&mut self, sha: &str, text: &Text, replace: Option<u64>) -> Result<Option<u64>, String>;
    /// Write what to say on a pull request. `kept`: the id of the comment kept up to date, when
    /// known. Gives back the id of the kept comment after the write.
    fn say(&mut self, pr: u64, s: &Say, kept: Option<u64>) -> Result<Option<u64>, String>;
    /// How many requests this part has sent to GitHub so far: a count that only grows.
    fn requests(&self) -> u64;
    /// Write what is remembered where it survives a restart (see `memory`).
    fn persist(&mut self, mem: &Memory) -> Result<(), String>;
    /// Finish a check that was left in progress, unless it ended in the meantime.
    fn close(&mut self, owed: &Owed, text: &Text) -> Result<(), String>;
    /// Whether each of these pull requests merges cleanly with its base branch, as GitHub says it now.
    /// A pull request whose head is no longer the one it was listed at is not in the answer (it is
    /// asked about again once the list has it), and one GitHub has not worked out yet is `Unknown`.
    /// The default answers what the listing said.
    fn mergeable(&mut self, open: &[&Open]) -> Result<BTreeMap<u64, Mergeable>, String> {
        Ok(open.iter().map(|o| (o.number, o.facts.mergeable)).collect())
    }
    /// The ids of the queue's own conflict checks on a commit that have not ended.
    fn open_checks(&mut self, _sha: &str) -> Result<Vec<u64>, String> {
        Ok(Vec::new())
    }
    /// Why the queue's own rules hold back a push into the branch of each of these pull requests
    /// now: its pause, or the freeze or closed merge window that holds the pull request back from
    /// landing (a push starts CI on it). A pull request that is not in the answer is not held back;
    /// rules that cannot be read hold all of them. The default holds nothing.
    fn holds(&mut self, _open: &[&Open]) -> BTreeMap<u64, String> {
        BTreeMap::new()
    }
    /// The last look before a push, read again at that moment (a local read): why it waits, or
    /// nothing. A pause or a freeze made since the pass began stops this push and not the next one.
    fn held_now(&mut self, _pr: &Open) -> Option<String> {
        None
    }
}

/// How many pull requests one request to GitHub asks about (`Port::mergeable`).
pub const ASK_AT_ONCE: usize = 50;
/// The part of a pass's requests, as a divisor, that looking for checks an earlier run left in progress may take.
const SWEEP_SHARE: u64 = 4;

/// A pushed commit with no workflow run seen is taken to have none to wait for after this long (seconds).
const UNTESTED_GRACE: u64 = 300;

/// The longest the checks of a push are waited for when the queue's own limit is none (seconds).
const CI_LIMIT_DEFAULT: u64 = 6 * 3600;

/// One attempt that ended, as the event log is to hear of it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Done {
    pub pr: u64,
    pub lands: Lands,
    pub settled: Settled,
    pub files: Vec<Seen>,
}

#[derive(Default, Debug, PartialEq, Eq)]
pub struct Pass {
    pub done: Vec<Done>,
    /// What a dry run says it would do.
    pub said: Vec<String>,
    /// What could not be written; the next pass tries what is still to do.
    pub errors: Vec<String>,
}

impl Pass {
    pub fn extend(&mut self, o: Pass) {
        self.done.extend(o.done);
        self.said.extend(o.said);
        self.errors.extend(o.errors);
    }
}

pub struct Run {
    pub rules: Vec<Resolver>,
    pub push: bool,
    pub update: UpdateMethod,
    pub caps: Caps,
    /// At most this many pull requests are worked on in a pass, and this many merge commits pushed in an hour.
    pub per_pass: usize,
    pub per_hour: usize,
    /// At most this many merge commits are pushed into the branch of one pull request in an hour, and in a day.
    pub per_pr_hour: usize,
    pub per_pr_day: usize,
    /// The requests to GitHub a pass may send for the conflicts (the shared list of labelled pull
    /// requests is the queue's, read once for all of it, and not counted here): a pull request is
    /// started only while fewer were sent, and what is left waits for the next pass, in order. One
    /// pull request is always started, so that work moves.
    pub budget: u64,
    /// How long the checks of a push are waited for (seconds): the queue's own CI time limit.
    pub ci_limit: u64,
    /// Now, in seconds.
    pub now: u64,
    /// The base branch and the label that queues a pull request, as the words use them.
    pub base: String,
    pub label: String,
    /// False: a dry run, which reads and says what it would do.
    pub write: bool,
    pub mem: Memory,
    /// Checks left in progress by an earlier run were closed (once, on the first pass).
    closed_owed: bool,
    /// This run started from nothing (no memory, or one that could not be read): the heads of the
    /// labelled pull requests are to be looked at for checks an earlier run left in progress.
    pub sweep: bool,
}

fn signature(a: &Attempt) -> String {
    let files: Vec<String> = a.files.iter().map(|f| format!("{}:{}", f.path, f.left.as_ref().map(|l| format!("{:?}", l.code)).unwrap_or_default())).collect();
    format!("{}|{:?}|{}", a.head, record(a).map(|r| r.0), files.join(","))
}

fn summary(plan: &Planned) -> String {
    let (done, left): (Vec<_>, Vec<_>) = plan.files.iter().partition(|f| f.left.is_none());
    let names = |v: &[&super::tree::FileResult]| v.iter().map(|f| code(&f.path)).collect::<Vec<_>>().join(", ");
    match (plan.capped.as_ref(), left.is_empty(), done.is_empty()) {
        (Some(c), _, _) => format!("would leave it: {}", c.why),
        (None, _, _) if plan.files.is_empty() => "would do nothing: it finds no conflict to settle".into(),
        (None, true, _) => format!("would merge the base branch into it, settling {}", names(&done)),
        (None, false, _) => format!("would push nothing: {} still conflict", names(&left)),
    }
}

/// Settle the conflict of a pull request with the batch built so far (`tip`): the merge commit
/// that goes on the build branch when every conflicting file is settled, and what was tried. Err:
/// not now (the time for settling files in this pass is spent, or settlings that ran over their
/// time are still running): the batch is built again on a later pass, and the pull request is not
/// taken out of it for that.
pub fn in_batch(objs: &mut dyn Objects, rules: &[Resolver], caps: Caps, base: &str, pr: u64, head: &str, tip: &str) -> Result<(Attempt, Option<String>), String> {
    let attempt = |outcome: Outcome, files: Vec<super::tree::FileResult>| Attempt { pr, head: head.into(), onto: tip.into(), base: base.into(), lands: Lands::Batch, outcome, files };
    if let Some(c) = objs.clock().filter(|c| c.over()) {
        return Err(format!("the time for settling the files of conflicts in one pass ({:?}) is spent: #{pr} goes on in the next", c.limit()));
    }
    let plan = match plan_merge(objs, rules, caps, tip, head) {
        Ok(p) => p,
        Err(e) => return Ok((attempt(Outcome::Failed { reason: format!("the merge could not be read from GitHub: {e}"), needs_person: false }, Vec::new()), None)),
    };
    if let Some(why) = plan.later {
        return Err(format!("#{pr} waits for a later pass: {why}"));
    }
    if let Some(c) = &plan.capped {
        return Ok((attempt(Outcome::Failed { reason: c.why.clone(), needs_person: true }, plan.files), None));
    }
    if plan.resolves() {
        let message = format!("Merge #{pr} into {base}");
        return Ok(match commit_plan(objs, &plan, tip, &[tip.to_string(), head.to_string()], &message) {
            Ok(c) => (attempt(Outcome::Resolved { commit: c.clone() }, plan.files), Some(c)),
            Err(e) => (attempt(Outcome::Failed { reason: e, needs_person: false }, plan.files), None),
        });
    }
    let outcome = if plan.nothing_to_settle() { Outcome::NothingToSettle } else { Outcome::Left };
    Ok((attempt(outcome, plan.files), None))
}

impl Run {
    pub fn new(base: &str, label: &str, write: bool) -> Run {
        Run { rules: Vec::new(), push: false, update: UpdateMethod::Merge, caps: Caps { max_files: 50, max_bytes: 1 << 20 }, per_pass: 3, per_hour: 12, per_pr_hour: 2, per_pr_day: 6, budget: 400, ci_limit: CI_LIMIT_DEFAULT, now: 0, base: base.into(), label: label.into(), write, mem: Memory::default(), closed_owed: false, sweep: false }
    }

    /// Show an attempt on its pull request: the check (on `sha`, finishing `replace` where there
    /// is one), and what the comments ask for.
    fn show(&mut self, port: &mut dyn Port, a: &Attempt, sha: &str, replace: Option<u64>, pass: &mut Pass) {
        if let Err(e) = port.check(sha, &check_text(a), replace) {
            pass.errors.push(format!("#{}: {e}", a.pr));
        }
        let had = self.mem.kept.get(&a.pr).copied();
        let mut kept = had;
        for s in comments(a, had.is_some(), &self.label) {
            match port.say(a.pr, &s, kept) {
                Ok(id) => {
                    if matches!(s, Say::Kept(_)) {
                        kept = id;
                    }
                    if matches!(s, Say::Collapse(_)) {
                        kept = None;
                    }
                }
                Err(e) => pass.errors.push(format!("#{}: {e}", a.pr)),
            }
        }
        match kept {
            Some(id) => {
                self.mem.kept.insert(a.pr, id);
            }
            None => {
                self.mem.kept.remove(&a.pr);
            }
        }
    }

    fn finish(&mut self, a: &Attempt, pass: &mut Pass) {
        if let Some((settled, files)) = record(a) {
            pass.done.push(Done { pr: a.pr, lands: a.lands, settled, files });
        }
    }

    /// An attempt made while a batch was built. The batch already carries the resolution, or the
    /// pull request is taken out by the queue itself; this only shows it.
    pub fn batch(&mut self, port: &mut dyn Port, attempts: &[Attempt]) -> Pass {
        let mut pass = Pass::default();
        for a in attempts {
            let sig = signature(a);
            if self.mem.shown.get(&a.pr) == Some(&sig) {
                continue;
            }
            if !self.write {
                pass.said.push(format!("#{}: {}", a.pr, check_text(a).title));
                continue;
            }
            self.show(port, a, &a.head.clone(), None, &mut pass);
            self.mem.shown.insert(a.pr, sig);
            self.finish(a, &mut pass);
        }
        pass
    }

    /// The queue's batch settled the conflict of this head already, and a push would restart the
    /// batch that carries the resolution.
    fn settled_in_batch(&self, o: &Open) -> bool {
        self.mem.shown.get(&o.number).is_some_and(|s| s.starts_with(&format!("{}|", o.head)))
    }

    /// Write what is remembered where it survives a restart (a dry run writes nothing).
    fn save(&self, port: &mut dyn Port, pass: &mut Pass) {
        if self.write {
            if let Err(e) = port.persist(&self.mem) {
                pass.errors.push(e);
            }
        }
    }

    /// Finish the checks an earlier run left in progress (it stopped between writing a check and
    /// finishing it). Once, before anything else; one that cannot be finished now is tried again
    /// on the next pass.
    pub fn close_owed(&mut self, port: &mut dyn Port, pass: &mut Pass) {
        if self.closed_owed || !self.write {
            return;
        }
        self.closed_owed = true;
        for (n, owed) in self.mem.owed.clone() {
            match port.close(&owed, &interrupted()) {
                Ok(()) => {
                    self.mem.owed.remove(&n);
                }
                Err(e) => {
                    self.closed_owed = false;
                    pass.errors.push(format!("#{n}: the check left in progress could not be finished: {e}"));
                }
            }
        }
        self.save(port, pass);
    }

    /// A start from nothing does not know which checks an earlier run left in progress. The head of
    /// each labelled pull request is looked at, a few each pass within the pass's requests (one is
    /// always looked at), and a check of the queue's own on it that has not ended and that nothing in
    /// memory owns is finished. A check that cannot be finished is said once and not tried again.
    fn sweep_orphans(&mut self, port: &mut dyn Port, open: &[&Open], start: u64, pass: &mut Pass) {
        if !self.write {
            return;
        }
        if self.sweep {
            self.sweep = false;
            self.mem.sweep = open.iter().map(|o| o.number).collect();
        }
        if self.mem.sweep.is_empty() {
            return;
        }
        let mut todo: Vec<&Open> = open.iter().copied().filter(|o| self.mem.sweep.contains(&o.number)).collect();
        todo.sort_by_key(|o| o.number);
        // A quarter of the pass's requests at most (one look at least): after an empty memory every labelled
        // pull request is to be looked at, and the pass still has to push into the ones that conflict.
        let room = (self.budget / SWEEP_SHARE).max(1);
        let mut looked = 0;
        for o in todo {
            if looked > 0 && port.requests().saturating_sub(start) >= room {
                break;
            }
            looked += 1;
            let ids = match port.open_checks(&o.head) {
                Ok(ids) => ids,
                Err(e) => {
                    pass.errors.push(format!("#{}: the checks on its head could not be listed: {e}", o.number));
                    continue;
                }
            };
            for id in ids.into_iter().filter(|id| !self.mem.owed.values().any(|w| w.id == *id)) {
                if let Err(e) = port.close(&Owed { sha: o.head.clone(), id }, &interrupted()) {
                    pass.errors.push(format!("#{}: a check left in progress by an earlier run could not be finished: {e}", o.number));
                }
            }
            self.mem.sweep.remove(&o.number);
        }
        self.save(port, pass);
    }

    /// Merge the base branch into the labelled pull requests that conflict and may be pushed into.
    /// `labelled` is every open pull request that carries the queue's label, from the pass's shared
    /// list, read to the end (a read that failed or stopped early is not passed at all, so nothing
    /// is forgotten for it). The work done follows the ones whose head or base moved, in turn (the one
    /// worked on longest ago first), at most `per_pass` of them, `per_hour` pushes, and for one pull
    /// request `per_pr_hour` an hour and `per_pr_day` a day, and while the pass has requests
    /// left (`budget`): what is left waits for the next pass. Whether a pull request conflicts is
    /// asked of GitHub (`Port::mergeable`) for those the pass is about to work on, and what GitHub
    /// said is not asked again while the head and the base commit stand (`Memory::seen`).
    pub fn scan(&mut self, port: &mut dyn Port, labelled: &[Open]) -> Pass {
        let mut pass = Pass::default();
        let mut open: Vec<&Open> = labelled.iter().filter(|o| o.base == self.base).collect();
        // Only a complete list says who left the label: what is kept goes for them and for nobody else.
        self.mem.keep_only(&open.iter().map(|o| o.number).collect::<BTreeSet<_>>());
        // A commit from somebody else on a branch ends what was seen of its runs.
        let heads: std::collections::HashMap<u64, &str> = open.iter().map(|o| (o.number, o.head.as_str())).collect();
        self.mem.no_ci.retain(|n, c| heads.get(n) == Some(&c.as_str()));
        let (start, clock) = (port.requests(), port.clock());
        self.sweep_orphans(port, &open, start, &mut pass);
        if !self.push {
            return pass;
        }
        // What was remembered could not be read: nothing is known of what was pushed last, so nothing
        // is pushed for a while (batches are still settled; the caps bound what a start from nothing does).
        if self.mem.held(self.now) {
            pass.said.push(format!("pushes into pull requests are held for another {} min: what the conflict passes remembered could not be read, so what was pushed last is not known", self.mem.hold_until.saturating_sub(self.now).div_ceil(60)));
            return pass;
        }
        let onto = match port.base_sha() {
            Ok(b) => b,
            Err(e) => {
                pass.errors.push(e);
                return pass;
            }
        };
        // In turn: the pull request worked on longest ago first (one never worked on first of all), so that
        // a base branch that moves every minute does not give the pushes to the lowest numbers again and again.
        open.sort_by_key(|o| (self.mem.last.get(&o.number).copied().unwrap_or(0), o.number));
        let known = match self.ask_mergeable(port, &open, &onto, start) {
            Ok(k) => k,
            Err(e) => {
                pass.errors.push(format!("whether the pull requests merge cleanly with {} could not be read: {e}", code(&self.base)));
                return pass;
            }
        };
        let now = self.now;
        self.mem.hour.retain(|t| now.saturating_sub(*t) < 3600);
        self.mem.pushes.retain(|_, v| {
            v.retain(|t| now.saturating_sub(*t) < 86_400);
            !v.is_empty()
        });
        // The queue's own rules say once, for all the pull requests the pass would push into, whether a push waits.
        let candidates: Vec<&Open> = open.iter().copied().filter(|o| self.would_push(o, &onto, &known)).collect();
        let held = if candidates.is_empty() { BTreeMap::new() } else { port.holds(&candidates) };
        let (mut worked, mut started, mut carried) = (0, 0, 0);
        for o in open {
            let over = started > 0 && (port.requests().saturating_sub(start) >= self.budget || clock.as_ref().is_some_and(|c| c.over()));
            let said = self.said_of(o, &onto, &known);
            if self.write && said != Mergeable::Unknown {
                self.mem.seen.insert(o.number, Looked { head: o.head.clone(), onto: onto.clone(), conflicting: said == Mergeable::Conflicting });
            }
            // From here on the pull request is the one the list gave, with what GitHub said of its merge.
            let told;
            let o = if o.facts.mergeable == said {
                o
            } else {
                told = Open { facts: Facts { mergeable: said, ..o.facts.clone() }, ..o.clone() };
                &told
            };
            match said {
                Mergeable::Unknown => continue,
                Mergeable::Mergeable => {
                    if self.write && self.mem.kept.contains_key(&o.number) {
                        if over {
                            carried += 1;
                            continue;
                        }
                        started += 1;
                        self.settled_since(port, o, &onto, &mut pass);
                    }
                    continue;
                }
                Mergeable::Conflicting => {}
            }
            if let Err(why) = can_push(&o.facts, self.push, self.update) {
                if !self.write {
                    pass.said.push(format!("#{}: conflicts with {}, and the queue would not push into it: {}", o.number, code(&self.base), why.why()));
                }
                continue;
            }
            if self.settled_in_batch(o) || !due(self.mem.tried.get(&o.number), &o.head, &onto) || !self.retry_ready(o, &onto) {
                continue;
            }
            // Held back by the queue's pause, freeze or merge window: nothing is remembered of it, so it is looked at when that lifts.
            if let Some(why) = held.get(&o.number) {
                let wait = if self.write { "waits" } else { "would wait" };
                pass.said.push(format!("#{}: conflicts with {}: {wait}, the queue holds it back: {why}", o.number, code(&self.base)));
                continue;
            }
            if self.waits_at_its_bound(port, o, &onto, &mut pass) {
                continue;
            }
            if worked >= self.per_pass || self.mem.hour.len() >= self.per_hour {
                if !self.write {
                    pass.said.push(format!("#{}: conflicts with {}: would wait, the limits of {} a pass and {} pushes an hour are used up", o.number, code(&self.base), self.per_pass, self.per_hour));
                }
                continue;
            }
            if over {
                carried += 1;
                continue;
            }
            started += 1;
            match self.waits_for_its_tests(port, o, &onto, &mut pass) {
                Ok(Some(commit)) => {
                    self.announce(port, o, &onto, Outcome::Waits { commit }, &mut pass);
                    continue;
                }
                Ok(None) => {}
                Err(e) => {
                    pass.errors.push(format!("#{}: {e}", o.number));
                    continue;
                }
            }
            match port.guarded(o) {
                Ok(None) => {}
                Ok(Some(why)) => {
                    if self.write {
                        self.mem.tried.insert(o.number, Tried { head: o.head.clone(), onto: onto.clone() });
                    }
                    pass.errors.push(format!("#{}: not pushed into {}: {why}", o.number, code(&o.head_ref)));
                    continue;
                }
                Err(e) => {
                    pass.errors.push(format!("#{}: {e}", o.number));
                    continue;
                }
            }
            worked += 1;
            if self.write {
                self.mem.last.insert(o.number, self.now);
            }
            self.push_into(port, o, &onto, &mut pass);
        }
        if carried > 0 {
            let settled = clock.as_ref().map(|c| format!(" and settles files for at most {:?} (`conflict_seconds_per_pass`; this one took {:?})", c.limit(), c.spent())).unwrap_or_default();
            pass.said.push(format!("{carried} pull requests wait for the next pass: a pass sends at most {} requests to GitHub for the conflicts (`conflict_requests_per_pass`){settled}, and this one sent {}", self.budget, port.requests().saturating_sub(start)));
        }
        pass
    }

    /// A pull request whose branch has taken the pushes the queue allows (`at_its_bound`) waits, and is told once, when it
    /// gets there, in a neutral check on its head (a dry run says it each time and keeps nothing). True: it waits.
    fn waits_at_its_bound(&mut self, port: &mut dyn Port, o: &Open, onto: &str, pass: &mut Pass) -> bool {
        let Some((kind, why)) = self.at_its_bound(o.number) else {
            if self.write && self.mem.bounded.remove(&o.number).is_some() {
                self.save(port, pass);
            }
            return false;
        };
        if !self.write {
            pass.said.push(format!("#{}: conflicts with {}: would wait, {why}", o.number, code(&self.base)));
        } else if self.mem.bounded.get(&o.number).map(String::as_str) != Some(kind) {
            self.mem.bounded.insert(o.number, kind.to_string());
            pass.said.push(format!("#{}: conflicts with {}: waits, {why}", o.number, code(&self.base)));
            let a = Attempt { pr: o.number, head: o.head.clone(), onto: onto.into(), base: self.base.clone(), lands: Lands::Push, outcome: Outcome::Limited { why }, files: Vec::new() };
            self.show(port, &a, &o.head, None, pass);
            self.save(port, pass);
        }
        true
    }

    /// Whether the pushes into this pull request's branch have reached what the queue allows (`per_pr_hour` in the last
    /// hour, `per_pr_day` in the last day): which bound it is (the one that ends last), and the words that say it and when
    /// the next push may be made.
    fn at_its_bound(&self, n: u64) -> Option<(&'static str, String)> {
        let times = self.mem.pushes.get(&n)?;
        let mut found: Option<(u64, &'static str, String)> = None;
        for (kind, secs, limit, setting) in [("hour", 3600u64, self.per_pr_hour, "conflict_push_per_pr_per_hour"), ("day", 86_400, self.per_pr_day, "conflict_push_per_pr_per_day")] {
            let mut recent: Vec<u64> = times.iter().copied().filter(|t| self.now.saturating_sub(*t) < secs).collect();
            if limit == 0 || recent.len() < limit {
                continue;
            }
            recent.sort_unstable();
            // Room is made when the push that is `limit` from the newest is older than the span.
            let wait = (recent[recent.len() - limit] + secs).saturating_sub(self.now);
            let span = if wait >= 3600 { format!("{} h", wait.div_ceil(3600)) } else { format!("{} min", wait.div_ceil(60)) };
            let why = format!("{} merge commits were pushed into its branch in the last {kind}, as many as the queue pushes into one branch (`{setting}` = {limit}); the next may be pushed in about {span}.", recent.len());
            if found.as_ref().is_none_or(|(w, ..)| wait > *w) {
                found = Some((wait, kind, why));
            }
        }
        found.map(|(_, kind, why)| (kind, why))
    }

    /// What is known of whether the pull request merges: what GitHub said at this head and base
    /// commit and was kept, else what it said in answer to the question of this pass, else nothing.
    fn said_of(&self, o: &Open, onto: &str, known: &BTreeMap<u64, Mergeable>) -> Mergeable {
        let remembered = self.mem.seen.get(&o.number).filter(|s| s.head == o.head && s.onto == onto).map(|s| if s.conflicting { Mergeable::Conflicting } else { Mergeable::Mergeable });
        remembered.or_else(|| known.get(&o.number).copied()).unwrap_or(Mergeable::Unknown)
    }

    /// Whether the scan would push into this pull request if the queue's rules let it: it conflicts, it
    /// is one the queue may push into, and nothing about its last try or its tests makes it wait.
    fn would_push(&self, o: &Open, onto: &str, known: &BTreeMap<u64, Mergeable>) -> bool {
        let said = self.said_of(o, onto, known);
        said == Mergeable::Conflicting && can_push(&Facts { mergeable: said, ..o.facts.clone() }, self.push, self.update).is_ok() && !self.settled_in_batch(o) && due(self.mem.tried.get(&o.number), &o.head, onto) && self.retry_ready(o, onto)
    }

    /// Ask GitHub whether the pull requests the pass is about to work on merge cleanly: those that
    /// would be pushed into if they conflict, and the ones with a kept comment (looked at to see
    /// whether they merge now). What GitHub said at this head and base commit is not asked
    /// again (`Memory::seen`), so an unchanged pass asks nothing. A dry run says what it would do for each pull
    /// request that conflicts, so it asks about all. As many as the pass's requests allow
    /// (`ASK_AT_ONCE` to a request, one request is always sent), in the order the pass works in.
    fn ask_mergeable(&self, port: &mut dyn Port, open: &[&Open], onto: &str, start: u64) -> Result<BTreeMap<u64, Mergeable>, String> {
        let wanted: Vec<&Open> = open
            .iter()
            .copied()
            .filter(|o| {
                let seen = self.mem.seen.get(&o.number).is_some_and(|s| s.head == o.head && s.onto == onto);
                !seen && (!self.write || self.mem.kept.contains_key(&o.number) || (can_push(&Facts { mergeable: Mergeable::Conflicting, ..o.facts.clone() }, self.push, self.update).is_ok() && !self.settled_in_batch(o) && due(self.mem.tried.get(&o.number), &o.head, onto) && self.retry_ready(o, onto)))
            })
            .collect();
        if wanted.is_empty() {
            return Ok(BTreeMap::new());
        }
        let room = (self.budget.saturating_sub(port.requests().saturating_sub(start)).max(1) as usize).saturating_mul(ASK_AT_ONCE);
        port.mergeable(&wanted[..wanted.len().min(room)])
    }

    /// Not before the wait that follows a failure that may pass is over, for the same head and base.
    fn retry_ready(&self, o: &Open, onto: &str) -> bool {
        self.mem.failed.get(&o.number).is_none_or(|f| f.head != o.head || f.onto != onto || self.now >= f.next)
    }

    /// The commit pushed into this pull request last, when it is still its head and its checks have
    /// not ended: the next push waits for the test of the one before. The wait has an end: the
    /// queue's own CI time limit for a run that does not finish, the grace for a push that starts
    /// none; either is said once, and the pull request is looked at on its merits again. A branch
    /// seen to start no run is remembered (`no_ci`) and not waited on again until somebody else
    /// pushes to it.
    fn waits_for_its_tests(&mut self, port: &mut dyn Port, o: &Open, onto: &str, pass: &mut Pass) -> Result<Option<String>, String> {
        let Some(sent) = self.mem.sent.get(&o.number).cloned() else { return Ok(None) };
        if sent.commit != o.head || self.mem.no_ci.get(&o.number) == Some(&sent.commit) {
            return Ok(None);
        }
        let age = self.now.saturating_sub(sent.at);
        let limit = if self.ci_limit == 0 { CI_LIMIT_DEFAULT } else { self.ci_limit };
        match port.running(&sent.commit)? {
            Some(false) => Ok(None),
            Some(true) if age < limit => Ok(Some(sent.commit)),
            None if age < UNTESTED_GRACE => Ok(Some(sent.commit)),
            Some(true) => {
                self.announce(port, o, onto, Outcome::TooSlow { commit: sent.commit, secs: limit }, pass);
                Ok(None)
            }
            None => {
                if self.write {
                    self.mem.no_ci.insert(o.number, sent.commit.clone());
                    self.save(port, pass);
                }
                self.announce(port, o, onto, Outcome::NoCi { commit: sent.commit }, pass);
                Ok(None)
            }
        }
    }

    /// Say once, for this head and base, why a pull request is not pushed into now (it waits for the
    /// checks of its last push, or stopped waiting for them).
    fn announce(&mut self, port: &mut dyn Port, o: &Open, onto: &str, outcome: Outcome, pass: &mut Pass) {
        let (tag, said) = match &outcome {
            Outcome::Waits { commit } => (commit.clone(), "waits for the checks of the merge it was pushed last".to_string()),
            Outcome::NoCi { commit } => (format!("no-ci:{commit}"), "no workflow ran on the merge pushed into it last, and the queue does not wait for one".to_string()),
            Outcome::TooSlow { commit, secs } => (format!("too-slow:{commit}"), format!("the checks of the merge pushed into it last still run after {} minutes: the queue stops waiting for them", secs / 60)),
            _ => return,
        };
        let sig = format!("{}|{onto}|{tag}", o.head);
        if self.mem.waiting.get(&o.number) == Some(&sig) {
            return;
        }
        if !self.write {
            pass.said.push(format!("#{}: conflicts with {}: {said}", o.number, code(&self.base)));
            return;
        }
        let a = Attempt { pr: o.number, head: o.head.clone(), onto: onto.into(), base: self.base.clone(), lands: Lands::Push, outcome, files: Vec::new() };
        self.show(port, &a, &o.head, None, pass);
        self.mem.waiting.insert(o.number, sig);
    }

    /// A pull request that no longer conflicts and had the kept comment: collapse it.
    fn settled_since(&mut self, port: &mut dyn Port, o: &Open, onto: &str, pass: &mut Pass) {
        let a = Attempt { pr: o.number, head: o.head.clone(), onto: onto.into(), base: self.base.clone(), lands: Lands::Push, outcome: Outcome::NoLongerConflicts, files: Vec::new() };
        self.show(port, &a, &o.head, None, pass);
    }

    /// A failure that may pass is tried again after a wait that grows, `MAX_TRIES` times in all for
    /// this head and base commit, and said in the check each time; after the last it is a failure
    /// like any other, which the next commit to either end ends.
    fn transient(&mut self, o: &Open, onto: &str, reason: String) -> Outcome {
        if !self.write {
            return Outcome::Failed { reason, needs_person: false };
        }
        let tries = match self.mem.failed.get(&o.number) {
            Some(f) if f.head == o.head && f.onto == onto => f.tries + 1,
            _ => 1,
        };
        if tries >= MAX_TRIES {
            self.mem.failed.remove(&o.number);
            return Outcome::Failed { reason: format!("{reason} It failed {tries} times in a row, so the queue stops trying until the pull request or {} has a new commit.", code(&self.base)), needs_person: true };
        }
        let wait = backoff(tries);
        self.mem.failed.insert(o.number, Failure { head: o.head.clone(), onto: onto.into(), tries, next: self.now + wait });
        let span = if wait >= 3600 { format!("{} h", wait / 3600) } else { format!("{} min", wait.div_ceil(60)) };
        Outcome::Failed { reason: format!("{reason} It tries again in {span} (try {tries} of {MAX_TRIES})."), needs_person: false }
    }

    fn push_into(&mut self, port: &mut dyn Port, o: &Open, onto: &str, pass: &mut Pass) {
        let base = self.base.clone();
        let attempt = |outcome: Outcome, files: Vec<super::tree::FileResult>| Attempt { pr: o.number, head: o.head.clone(), onto: onto.into(), base: base.clone(), lands: Lands::Push, outcome, files };
        let plan = match plan_merge(port, &self.rules, self.caps, onto, &o.head) {
            Ok(p) => p,
            Err(e) => {
                let outcome = self.transient(o, onto, format!("the merge could not be read from GitHub: {e}"));
                let a = attempt(outcome, Vec::new());
                self.after(port, &a, &o.head, o, None, pass);
                return;
            }
        };
        if let Some(why) = &plan.later {
            // Not the author's doing, so nothing is said to them and nothing is remembered: the next pass tries it.
            pass.said.push(format!("#{}: conflicts with {}: waits for a later pass: {why}", o.number, code(&self.base)));
            return;
        }
        if !self.write {
            pass.said.push(format!("#{}: conflicts with {}: {}", o.number, code(&self.base), summary(&plan)));
            return;
        }
        // The check that says the queue is working on it, finished by whatever the outcome is. Its
        // id is kept where a restart finds it: a check nobody finishes stays "in progress" for good.
        let mut started = None;
        let (outcome, mut sha) = if let Some(c) = &plan.capped {
            (Outcome::Failed { reason: c.why.clone(), needs_person: true }, o.head.clone())
        } else if plan.resolves() {
            // The last look at the queue's rules before anything is written: a pause made since the pass began holds this push.
            if let Some(why) = port.held_now(o) {
                pass.said.push(format!("#{}: conflicts with {}: not pushed now, the queue holds it back: {why}", o.number, code(&self.base)));
                return;
            }
            started = port.check(&o.head, &check_text(&attempt(Outcome::Resolving, plan.files.clone())), None).unwrap_or(None);
            if let Some(id) = started {
                self.mem.owed.insert(o.number, Owed { sha: o.head.clone(), id });
                self.save(port, pass);
            }
            let message = format!("Merge branch '{}' into {}", self.base, o.head_ref);
            match commit_plan(port, &plan, onto, &[o.head.clone(), onto.to_string()], &message).map(|c| (port.push(o, &c), c)) {
                Ok((Ok(Pushed::Done), c)) => {
                    self.mem.sent.insert(o.number, Sent { commit: c.clone(), at: self.now });
                    self.mem.hour.push(self.now);
                    self.mem.pushes.entry(o.number).or_default().push(self.now);
                    // A branch known to start no run is not waited on: the new head is the one it is known at.
                    if self.mem.no_ci.contains_key(&o.number) {
                        self.mem.no_ci.insert(o.number, c.clone());
                    }
                    self.save(port, pass);
                    (Outcome::Resolved { commit: c.clone() }, c)
                }
                Ok((Ok(Pushed::Moved), _)) => (Outcome::MovedOn, o.head.clone()),
                Ok((Ok(Pushed::Held(why)), _)) => {
                    pass.said.push(format!("#{}: conflicts with {}: waits, the queue holds it back (the merge commit made is left on no branch): {why}", o.number, code(&self.base)));
                    (Outcome::Held { why }, o.head.clone())
                }
                Ok((Ok(Pushed::Refused(why)), _)) => (Outcome::Failed { reason: format!("GitHub refused the push: {why}"), needs_person: true }, o.head.clone()),
                Ok((Err(e), _)) | Err(e) => (self.transient(o, onto, e), o.head.clone()),
            }
        } else if plan.nothing_to_settle() {
            (Outcome::NothingToSettle, o.head.clone())
        } else {
            (Outcome::Left, o.head.clone())
        };
        if matches!(outcome, Outcome::MovedOn) {
            sha = o.head.clone();
        }
        let a = attempt(outcome, plan.files.clone());
        self.after(port, &a, &sha, o, started, pass);
    }

    /// `started`: the check opened on the head before the push, to be finished whatever came of it.
    fn after(&mut self, port: &mut dyn Port, a: &Attempt, sha: &str, o: &Open, started: Option<u64>, pass: &mut Pass) {
        if !self.write {
            return;
        }
        // On the new commit the check is a new one; the one on the old head is closed with the same words.
        let on_head = sha == o.head;
        if let (Some(id), false) = (started, on_head) {
            if let Err(e) = port.check(&o.head, &check_text(a), Some(id)) {
                pass.errors.push(format!("#{}: {e}", a.pr));
            }
        }
        self.show(port, a, sha, started.filter(|_| on_head), pass);
        // The next commit to the pull request or to the base branch is what starts a new try; a
        // failure that may pass is tried again after its wait instead (`transient`).
        let again = matches!(a.outcome, Outcome::Failed { needs_person: false, .. });
        if !again {
            self.mem.failed.remove(&o.number);
            if !matches!(a.outcome, Outcome::MovedOn | Outcome::Held { .. }) {
                self.mem.tried.insert(o.number, Tried { head: o.head.clone(), onto: a.onto.clone() });
            }
        }
        self.mem.waiting.remove(&o.number);
        self.mem.owed.remove(&o.number);
        self.save(port, pass);
        self.finish(a, pass);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::conflict::eligible::Methods;
    use crate::conflict::testing::Mem;
    use crate::conflict::LeftCode;
    use std::collections::HashMap;

    /// One check as the fake keeps it: a run written once and finished by the next write that names it.
    #[derive(Debug, Clone)]
    struct Run1 {
        sha: String,
        conclusion: Option<&'static str>,
    }

    #[derive(Default)]
    struct Fake {
        mem: Mem,
        prs: Vec<Open>,
        /// Where the base branch is (empty: at `ours`).
        base: String,
        /// Where each head branch is, by name: a push over a branch that is elsewhere is not a fast-forward.
        branches: HashMap<String, String>,
        pushed: Vec<(u64, String)>,
        push_answer: Option<Pushed>,
        push_error: Option<String>,
        guard: Option<Result<Option<String>, String>>,
        running: Option<Option<bool>>,
        asked_running: u32,
        runs: Vec<Run1>,
        checks: Vec<(String, String, Option<&'static str>)>,
        said: Vec<(u64, Say, Option<u64>)>,
        next_comment: u64,
        /// Requests "sent": one for every call of the port or of the objects.
        sent: u64,
        /// What was written as the memory, each time.
        persisted: Vec<Memory>,
        /// The checks `close` finished, by id.
        closed: Vec<u64>,
        /// What `close` answers (None: it works).
        close_error: Option<String>,
        /// The time for settling files in this pass (None: not counted).
        clock: Option<std::sync::Arc<crate::conflict::guard::Clock>>,
        /// The commits whose checks `open_checks` was asked for.
        listed: Vec<String>,
        /// The pull requests each question about their merge was asked for, and what GitHub says in place of the listing.
        asked: Vec<Vec<u64>>,
        says: std::collections::BTreeMap<u64, Mergeable>,
        says_error: Option<String>,
        /// What the queue's own rules hold back (by pull request), what they hold back at the last look, and
        /// the pull requests each question about them was asked for.
        holding: std::collections::BTreeMap<u64, String>,
        holding_now: Option<String>,
        asked_holds: Vec<Vec<u64>>,
    }

    /// What a test hands the scan as the labelled set.
    trait Labelled: Port {
        fn labelled(&self) -> Vec<Open>;
    }

    impl Labelled for Fake {
        fn labelled(&self) -> Vec<Open> {
            self.prs.clone()
        }
    }

    impl Run {
        /// The scan over what the fake says is labelled, at no cost for the read.
        fn scan_fake(&mut self, p: &mut impl Labelled) -> Pass {
            let list = p.labelled();
            self.scan(p, &list)
        }
    }

    impl Fake {
        /// Checks that were opened and never finished.
        fn dangling(&self) -> Vec<Run1> {
            self.runs.iter().filter(|r| r.conclusion.is_none()).cloned().collect()
        }
    }

    impl Objects for Fake {
        fn merge_base(&mut self, a: &str, b: &str) -> Result<String, String> {
            self.sent += 1;
            self.mem.merge_base(a, b)
        }
        fn files(&mut self, c: &str) -> Result<crate::conflict::tree::Files, String> {
            self.sent += 1;
            self.mem.files(c)
        }
        fn blob(&mut self, sha: &str) -> Result<Vec<u8>, String> {
            self.sent += 1;
            Objects::blob(&mut self.mem, sha)
        }
        fn tree(&mut self, on: &str, ch: &[crate::conflict::tree::Change]) -> Result<String, String> {
            self.sent += 1;
            self.mem.tree(on, ch)
        }
        fn commit(&mut self, t: &str, p: &[String], m: &str) -> Result<String, String> {
            self.sent += 1;
            self.mem.commit(t, p, m)
        }
        fn clock(&self) -> Option<std::sync::Arc<crate::conflict::guard::Clock>> {
            self.clock.clone()
        }
    }

    impl Port for Fake {
        fn base_sha(&mut self) -> Result<String, String> {
            self.sent += 1;
            Ok(if self.base.is_empty() { "ours".into() } else { self.base.clone() })
        }
        fn guarded(&mut self, _: &Open) -> Result<Option<String>, String> {
            self.sent += 1;
            self.guard.clone().unwrap_or(Ok(None))
        }
        fn running(&mut self, _: &str) -> Result<Option<bool>, String> {
            self.sent += 1;
            self.asked_running += 1;
            Ok(self.running.unwrap_or(Some(false)))
        }
        /// The branch is where the merge was built from, or the push is not a fast-forward.
        fn push(&mut self, pr: &Open, commit: &str) -> Result<Pushed, String> {
            self.sent += 1;
            if let Some(e) = &self.push_error {
                return Err(e.clone());
            }
            if let Some(a) = &self.push_answer {
                return Ok(a.clone());
            }
            match self.branches.get(&pr.head_ref) {
                Some(at) if *at != pr.head => Ok(Pushed::Moved),
                _ => {
                    self.pushed.push((pr.number, commit.into()));
                    self.branches.insert(pr.head_ref.clone(), commit.into());
                    Ok(Pushed::Done)
                }
            }
        }
        fn check(&mut self, sha: &str, t: &crate::conflict::report::Text, replace: Option<u64>) -> Result<Option<u64>, String> {
            self.sent += 1;
            self.checks.push((sha.into(), t.title.clone(), t.conclusion));
            Ok(Some(match replace {
                Some(id) => {
                    let r = &mut self.runs[id as usize];
                    assert_eq!(r.sha, sha, "a check is finished on the commit it was opened on");
                    r.conclusion = t.conclusion;
                    id
                }
                None => {
                    self.runs.push(Run1 { sha: sha.into(), conclusion: t.conclusion });
                    self.runs.len() as u64 - 1
                }
            }))
        }
        fn say(&mut self, pr: u64, s: &Say, kept: Option<u64>) -> Result<Option<u64>, String> {
            self.sent += 1;
            self.said.push((pr, s.clone(), kept));
            Ok(match s {
                Say::Kept(_) => Some(kept.unwrap_or_else(|| {
                    self.next_comment += 1;
                    self.next_comment
                })),
                _ => None,
            })
        }
        fn requests(&self) -> u64 {
            self.sent
        }
        fn persist(&mut self, mem: &Memory) -> Result<(), String> {
            self.persisted.push(mem.clone());
            Ok(())
        }
        fn mergeable(&mut self, open: &[&Open]) -> Result<std::collections::BTreeMap<u64, Mergeable>, String> {
            self.sent += 1;
            self.asked.push(open.iter().map(|o| o.number).collect());
            if let Some(e) = &self.says_error {
                return Err(e.clone());
            }
            Ok(open.iter().map(|o| (o.number, self.says.get(&o.number).copied().unwrap_or(o.facts.mergeable))).collect())
        }
        fn holds(&mut self, open: &[&Open]) -> std::collections::BTreeMap<u64, String> {
            self.asked_holds.push(open.iter().map(|o| o.number).collect());
            open.iter().filter_map(|o| self.holding.get(&o.number).map(|w| (o.number, w.clone()))).collect()
        }
        fn held_now(&mut self, _: &Open) -> Option<String> {
            self.holding_now.clone()
        }
        fn open_checks(&mut self, sha: &str) -> Result<Vec<u64>, String> {
            self.sent += 1;
            self.listed.push(sha.to_string());
            Ok(self.runs.iter().enumerate().filter(|(_, r)| r.sha == sha && r.conclusion.is_none()).map(|(i, _)| i as u64).collect())
        }
        fn close(&mut self, owed: &Owed, t: &crate::conflict::report::Text) -> Result<(), String> {
            self.sent += 1;
            if let Some(e) = &self.close_error {
                return Err(e.clone());
            }
            self.closed.push(owed.id);
            self.runs[owed.id as usize].conclusion = t.conclusion;
            Ok(())
        }
    }

    fn open(n: u64, head: &str) -> Open {
        let facts = Facts { draft: false, opted_out: false, author: "alice".into(), fork: false, head_is_base_or_default: false, own_branch: false, methods: Methods { merge: true, squash: true, rebase: false }, mergeable: Mergeable::Conflicting };
        Open { number: n, head: head.into(), base: "main".into(), labels: vec!["ready-to-merge".into()], head_ref: format!("feature-{n}"), head_repo: "o/r".into(), facts }
    }

    /// base -> ours (main), theirs (the pull request): a changelog both added to.
    fn world(extra: &[(&str, &str, &str)]) -> Fake {
        let mut f = Fake::default();
        type Owned = Vec<(String, String, String)>;
        let with = |own: &str, other: &str| -> Owned {
            let mut v = vec![("CHANGELOG.md".to_string(), "100644".to_string(), format!("# Log\n\n- one\n{own}")), ("a.rs".to_string(), "100644".to_string(), format!("a{other}\n"))];
            v.extend(extra.iter().map(|(p, m, t)| (p.to_string(), m.to_string(), t.to_string())));
            v
        };
        fn as_ref(v: &Owned) -> Vec<(&str, &str, &str)> {
            v.iter().map(|(a, b, c)| (a.as_str(), b.as_str(), c.as_str())).collect()
        }
        let (b, o, t) = (with("", ""), with("- ours\n", "O"), with("- theirs\n", "T"));
        f.mem.commit_of("base", &[], &as_ref(&b));
        f.mem.commit_of("ours", &["base"], &as_ref(&o));
        f.mem.commit_of("head1", &["base"], &as_ref(&t));
        f.prs = vec![open(7, "head1")];
        f.branches.insert("feature-7".into(), "head1".into());
        f
    }

    fn run(push: bool) -> Run {
        let mut r = Run::new("main", "ready-to-merge", true);
        r.push = push;
        r.now = 1_000;
        r.rules = vec![Resolver { paths: Some(vec!["CHANGELOG.md".into()]), strategy: Some(queue_settings::Strategy::Union), ..Resolver::default() }, Resolver { paths: Some(vec!["a.rs".into()]), strategy: Some(queue_settings::Strategy::Theirs), ..Resolver::default() }];
        r
    }

    #[test]
    fn a_conflicting_pull_request_gets_the_base_merged_in_and_pushed_when_every_file_is_settled() {
        let mut f = world(&[]);
        let mut r = run(true);
        let pass = r.scan_fake(&mut f);
        assert_eq!(f.pushed.len(), 1, "{pass:?}");
        let (pr, commit) = f.pushed[0].clone();
        assert_eq!(pr, 7);
        assert_eq!(f.mem.parents[&commit], ["head1", "ours"]);
        assert_eq!(f.mem.messages, ["Merge branch 'main' into feature-7\n\nConflicts-Settled-By: ci-pool merge queue\nRule: rule 1 CHANGELOG.md\nRule: rule 2 a.rs"], "the commit says what made it");
        assert_eq!(f.mem.text(&commit, "CHANGELOG.md").unwrap(), "# Log\n\n- one\n- ours\n- theirs\n");
        assert_eq!(f.mem.text(&commit, "a.rs").unwrap(), "aT\n");
        // The check goes on the new commit; the comment after a push is a new one; the check opened on the old head is finished.
        assert_eq!(f.checks.last().unwrap().0, commit);
        assert_eq!(f.checks.last().unwrap().1, "Conflicts with `main` resolved");
        assert!(f.dangling().is_empty(), "{:?}", f.runs);
        assert!(matches!(&f.said[..], [(7, Say::New(t), None)] if t.contains("git pull --no-rebase") && t.contains("the changes `main` made to it were dropped")), "{:?}", f.said);
        assert_eq!(pass.done, vec![Done { pr: 7, lands: Lands::Push, settled: Settled::Resolved, files: pass.done[0].files.clone() }]);
        assert_eq!(pass.done[0].files.len(), 2);
        assert_eq!(r.mem.tried[&7], Tried { head: "head1".into(), onto: "ours".into() });
        assert_eq!(r.mem.sent[&7], Sent { commit, at: 1_000 });
    }

    #[test]
    fn a_file_on_one_side_and_a_folder_of_the_same_name_on_the_other_is_left_to_its_author_and_nothing_is_pushed() {
        for (ours, theirs) in [(("docs", "a file\n"), ("docs/a.md", "in a folder\n")), (("docs/a.md", "in a folder\n"), ("docs", "a file\n"))] {
            let mut f = world(&[]);
            let (cl, a) = (("CHANGELOG.md", "100644", "# Log\n\n- one\n- ours\n"), ("a.rs", "100644", "aO\n"));
            f.mem.commit_of("ours", &["base"], &[cl, a, (ours.0, "100644", ours.1)]);
            f.mem.commit_of("head1", &["base"], &[("CHANGELOG.md", "100644", "# Log\n\n- one\n- theirs\n"), ("a.rs", "100644", "aT\n"), (theirs.0, "100644", theirs.1)]);
            let mut r = run(true);
            let pass = r.scan_fake(&mut f);
            assert!(f.pushed.is_empty() && f.mem.commits_made == 0, "the two files are settled by their rules and the plan still does not resolve: {pass:?}");
            assert_eq!(pass.done[0].settled, Settled::Left);
            assert_eq!(f.checks.last().unwrap().1, "1 file still conflicts with `main`");
            let left: Vec<_> = pass.done[0].files.iter().filter(|s| s.left.is_some()).collect();
            assert!(left.len() == 1 && left[0].left == Some(LeftCode::Layout) && left[0].path == "docs", "{left:?}");
        }
    }

    /// `n` pull requests, each with a changelog line of its own, all conflicting with the base branch.
    fn many(n: u64) -> Fake {
        let mut f = Fake::default();
        f.mem.commit_of("base", &[], &[("CHANGELOG.md", "100644", "# Log\n\n- one\n"), ("a.rs", "100644", "a\n")]);
        f.mem.commit_of("ours", &["base"], &[("CHANGELOG.md", "100644", "# Log\n\n- one\n- ours\n"), ("a.rs", "100644", "aO\n")]);
        for p in 1..=n {
            let (head, log) = (format!("head{p}"), format!("# Log\n\n- one\n- theirs{p}\n"));
            f.mem.commit_of(&head, &["base"], &[("CHANGELOG.md", "100644", &log), ("a.rs", "100644", "aT\n")]);
            f.prs.push(open(p, &head));
            f.branches.insert(format!("feature-{p}"), head);
            f.says.insert(p, Mergeable::Conflicting);
        }
        f
    }

    /// The base branch moves on by one commit (the `k`th), and a minute passes.
    fn base_moves(f: &mut Fake, r: &mut Run, k: u64) {
        let prev = if k == 0 { "ours".to_string() } else { format!("ours{k}") };
        let (name, log, a) = (format!("ours{}", k + 1), format!("# Log\n\n- one\n- ours{}\n", k + 1), format!("aO{}\n", k + 1));
        f.mem.commit_of(&name, &[prev.as_str()], &[("CHANGELOG.md", "100644", &log), ("a.rs", "100644", &a)]);
        f.base = name;
        r.now += 60;
    }

    /// The pull requests the pass pushed into have the merge commit as their head, and are counted.
    fn adopt(f: &mut Fake, pushes: &mut BTreeMap<u64, usize>) -> Vec<u64> {
        let done: Vec<(u64, String)> = std::mem::take(&mut f.pushed);
        f.persisted.clear();
        for (n, c) in &done {
            f.prs[(*n - 1) as usize].head = c.clone();
            *pushes.entry(*n).or_default() += 1;
        }
        done.into_iter().map(|(n, _)| n).collect()
    }

    #[test]
    fn the_pull_requests_are_taken_in_turn_the_one_worked_on_longest_ago_first_and_none_is_left_out() {
        let mut f = many(7);
        let mut r = run(true);
        r.per_pass = 2;
        r.per_hour = 1000;
        r.per_pr_hour = 1000;
        r.per_pr_day = 1000;
        let (mut order, mut pushes) = (Vec::new(), BTreeMap::new());
        for k in 0..5 {
            base_moves(&mut f, &mut r, k);
            r.scan_fake(&mut f);
            order.push(adopt(&mut f, &mut pushes));
        }
        assert_eq!(order, vec![vec![1, 2], vec![3, 4], vec![5, 6], vec![7, 1], vec![2, 3]], "{order:?}");
    }

    #[test]
    fn at_most_so_many_merge_commits_go_into_one_branch_in_an_hour_and_in_a_day_and_the_pull_request_is_told_once() {
        let mut f = many(1);
        let mut r = run(true);
        let (mut pushes, mut said) = (BTreeMap::new(), Vec::new());
        // The base moves every minute: the pull request conflicts again each time, and each push passes its checks at once.
        for k in 0..30 {
            base_moves(&mut f, &mut r, k);
            let pass = r.scan_fake(&mut f);
            said.extend(pass.said);
            adopt(&mut f, &mut pushes);
        }
        assert_eq!(pushes[&1], 2, "two an hour (`conflict_push_per_pr_per_hour`): {pushes:?}");
        let waits: Vec<_> = said.iter().filter(|s| s.contains("waits, 2 merge commits were pushed into its branch in the last hour")).collect();
        assert_eq!(waits.len(), 1, "told once, not on every pass: {said:?}");
        assert!(waits[0].contains("`conflict_push_per_pr_per_hour` = 2") && waits[0].contains("in about 58 min"), "{waits:?}");
        let told: Vec<_> = f.checks.iter().filter(|c| c.1.starts_with("Waiting: the queue has pushed into this branch")).collect();
        assert_eq!((told.len(), told[0].2), (1, Some("neutral")), "{:?}", f.checks);
        // An hour after the first push the pull request is pushed into again, for the third time; the day's bound is six.
        let mut k = 30;
        while r.now < 1_000 + 3_600 + 2 * 3_600 {
            base_moves(&mut f, &mut r, k);
            k += 1;
            r.scan_fake(&mut f);
            adopt(&mut f, &mut pushes);
        }
        assert!(pushes[&1] >= 5, "{pushes:?}");
        // Whatever the span, no hour holds more than two and no day more than six pushes into it.
        let mut at: Vec<u64> = r.mem.pushes[&1].clone();
        at.sort_unstable();
        assert!(at.windows(3).all(|w| w[2] - w[0] >= 3_600), "{at:?}");
        for _ in 0..(24 * 60) {
            base_moves(&mut f, &mut r, k);
            k += 1;
            r.scan_fake(&mut f);
            adopt(&mut f, &mut pushes);
            assert!(r.mem.pushes.get(&1).is_none_or(|v| v.len() <= 6), "the day's bound: {:?}", r.mem.pushes);
            assert!(r.mem.pushes.get(&1).is_none_or(|v| v.iter().filter(|t| r.now - **t < 3_600).count() <= 2), "the hour's bound: {:?}", r.mem.pushes);
        }
        assert!(r.mem.bounded.is_empty() || r.mem.bounded.contains_key(&1));
        // A dry run says what it would do and keeps nothing.
        let mut dry = Run::new("main", "ready-to-merge", false);
        dry.push = true;
        dry.now = r.now;
        dry.rules = r.rules.clone();
        dry.mem.pushes = r.mem.pushes.clone();
        base_moves(&mut f, &mut dry, k);
        let pass = dry.scan_fake(&mut f);
        assert!(pass.said.iter().any(|s| s.contains("would wait, ") && s.contains("merge commits were pushed into its branch")), "{:?}", pass.said);
        assert!(dry.mem.bounded.is_empty());
    }

    #[test]
    fn five_thousand_conflicting_pull_requests_under_a_base_that_moves_every_minute_all_get_their_turn_and_the_first_passes_still_push() {
        let mut f = many(5_000);
        let mut r = run(true);
        // A start from nothing: every head is to be looked at for checks an earlier run left open.
        r.sweep = true;
        let mut pushes: BTreeMap<u64, usize> = BTreeMap::new();
        let (mut first_pass, mut looked_at_first) = (0, 0);
        let mut swept_at = None;
        for k in 0..180 {
            base_moves(&mut f, &mut r, k);
            r.scan_fake(&mut f);
            let n = adopt(&mut f, &mut pushes).len();
            if k == 0 {
                (first_pass, looked_at_first) = (n, f.listed.len());
            }
            if swept_at.is_none() && r.mem.sweep.is_empty() {
                swept_at = Some(k);
            }
        }
        // Three hours at twelve an hour: thirty-six pushes, each into another pull request (before: three pull requests, one of them thirty times).
        let (distinct, most) = (pushes.len(), pushes.values().copied().max().unwrap_or(0));
        assert_eq!((distinct, most), (36, 1), "{pushes:?}");
        assert_eq!(first_pass, 3, "the first pass pushes as the others do");
        assert!(looked_at_first <= 100, "the look for checks left open takes a quarter of the pass's requests at most: {looked_at_first}");
        assert!(swept_at.is_some_and(|k| k <= 60), "and is done in time: {swept_at:?}");
    }

    #[test]
    fn nothing_is_pushed_when_one_file_is_left_and_the_author_is_told_which() {
        let mut f = world(&[("x.rs", "100644", "1\n")]);
        // The pull request and the base both rewrote x.rs, and no rule covers it.
        f.mem.commit_of("ours", &["base"], &[("CHANGELOG.md", "100644", "# Log\n\n- one\n- ours\n"), ("a.rs", "100644", "aO\n"), ("x.rs", "100644", "2\n")]);
        f.mem.commit_of("head1", &["base"], &[("CHANGELOG.md", "100644", "# Log\n\n- one\n- theirs\n"), ("a.rs", "100644", "aT\n"), ("x.rs", "100644", "3\n")]);
        let mut r = run(true);
        let pass = r.scan_fake(&mut f);
        assert!(f.pushed.is_empty() && f.mem.commits_made == 0, "all or nothing");
        assert_eq!(f.checks.last().unwrap().1, "1 file still conflicts with `main`");
        assert_eq!(f.checks.last().unwrap().2, Some("action_required"));
        // x.rs has no rule, so GitHub's own conflict says it all: no comment.
        assert!(f.said.is_empty(), "{:?}", f.said);
        assert_eq!(pass.done[0].settled, Settled::Left);
        assert_eq!(pass.done[0].files.iter().filter(|s| s.left == Some(LeftCode::NoRule)).count(), 1);
        // And it is not tried again until a commit changes one of the two sides.
        let again = r.scan_fake(&mut f);
        assert!(again.done.is_empty());
        f.prs[0].head = "head2".into();
        assert_eq!(r.scan_fake(&mut f).done.len(), 1);
    }

    #[test]
    fn a_manual_file_is_reported_with_a_kept_comment_and_collapsed_once_the_conflict_is_gone() {
        let mut f = world(&[]);
        let mut r = run(true);
        r.rules.push(Resolver { paths: Some(vec!["a.rs".into()]), strategy: Some(queue_settings::Strategy::Manual), ..Resolver::default() });
        r.scan_fake(&mut f);
        assert!(f.pushed.is_empty());
        let [(7, Say::Kept(t), None)] = &f.said[..] else { panic!("{:?}", f.said) };
        assert!(t.contains("`a.rs`: left") && t.ends_with(crate::conflict::report::KEPT_MARK), "{t}");
        assert_eq!(r.mem.kept[&7], 1);
        // GitHub's answer for this head and this base is not asked again: nothing changed.
        f.prs[0].facts.mergeable = Mergeable::Mergeable;
        r.scan_fake(&mut f);
        assert!(r.mem.kept.contains_key(&7) && f.asked.len() == 1, "{:?}", f.asked);
        // The author fixed it, by a new commit: GitHub no longer sees a conflict.
        f.prs[0].head = "head2".into();
        r.scan_fake(&mut f);
        assert!(matches!(f.said.last().unwrap(), (7, Say::Collapse(t), Some(1)) if t.contains("No longer conflicts")), "{:?}", f.said);
        assert!(r.mem.kept.is_empty());
        let n = f.said.len();
        r.scan_fake(&mut f);
        assert_eq!(f.said.len(), n, "said once");
    }

    #[test]
    fn a_pull_request_that_may_not_be_pushed_into_is_left_alone() {
        for change in [|o: &mut Open| o.facts.draft = true, |o: &mut Open| o.facts.opted_out = true, |o: &mut Open| o.facts.author = "renovate[bot]".into(), |o: &mut Open| o.facts.mergeable = Mergeable::Unknown, |o: &mut Open| o.facts.head_is_base_or_default = true] {
            let mut f = world(&[]);
            change(&mut f.prs[0]);
            let pass = run(true).scan_fake(&mut f);
            assert!(f.pushed.is_empty() && f.checks.is_empty() && f.said.is_empty() && pass.done.is_empty());
        }
        let mut f = world(&[]);
        assert!(run(false).scan_fake(&mut f).done.is_empty() && f.pushed.is_empty(), "conflict_push is off");
    }

    #[test]
    fn a_fork_is_never_written_to_even_from_its_default_branch_with_edits_allowed() {
        let mut f = world(&[]);
        f.prs[0].facts.fork = true;
        f.prs[0].head_repo = "alice/r".into();
        let pass = run(true).scan_fake(&mut f);
        assert!(f.pushed.is_empty() && f.checks.is_empty() && f.said.is_empty() && pass.done.is_empty() && f.mem.commits_made == 0, "{pass:?}");
        let mut dry = run(true);
        dry.write = false;
        assert!(dry.scan_fake(&mut f).said[0].contains("never writes to a fork's branch"), "named in a dry run");
    }

    #[test]
    fn a_head_branch_a_rule_guards_or_whose_rules_cannot_be_read_is_not_pushed_into() {
        let mut f = world(&[]);
        f.guard = Some(Ok(Some("ruleset `main rules` applies to it".into())));
        let mut r = run(true);
        let pass = r.scan_fake(&mut f);
        assert!(f.pushed.is_empty() && f.mem.commits_made == 0 && pass.done.is_empty(), "{pass:?}");
        assert!(pass.errors[0].contains("not pushed into `feature-7`: ruleset `main rules` applies to it"), "{:?}", pass.errors);
        assert!(r.scan_fake(&mut f).errors.is_empty(), "asked again only when a side moves");
        // What could not be read is not "no rule": nothing is pushed, and it is asked again.
        let mut f = world(&[]);
        f.guard = Some(Err("GET /repos/o/r/rules/branches/feature-7: 502".into()));
        let mut r = run(true);
        assert!(r.scan_fake(&mut f).errors[0].contains("502") && f.pushed.is_empty());
        assert!(r.mem.tried.is_empty());
        f.guard = Some(Ok(None));
        r.scan_fake(&mut f);
        assert_eq!(f.pushed.len(), 1);
    }

    #[test]
    fn a_branch_that_moved_after_the_merge_was_built_is_not_pushed_over() {
        let mut f = world(&[]);
        // The author pushed after the scan read the head: the branch is not at `head1` any more.
        f.branches.insert("feature-7".into(), "head-newer".into());
        let mut r = run(true);
        let pass = r.scan_fake(&mut f);
        assert!(f.pushed.is_empty());
        assert_eq!(pass.done[0].settled, Settled::MovedOn);
        assert!(r.mem.tried.is_empty() && r.mem.sent.is_empty(), "the next commit is tried at once");
        assert!(f.dangling().is_empty(), "{:?}", f.runs);
    }

    #[test]
    fn a_push_that_loses_a_race_or_is_refused_is_not_a_success_and_leaves_no_check_open() {
        let mut f = world(&[]);
        f.push_answer = Some(Pushed::Moved);
        let mut r = run(true);
        let pass = r.scan_fake(&mut f);
        assert_eq!(pass.done[0].settled, Settled::MovedOn);
        assert!(r.mem.tried.is_empty(), "the next commit is tried at once");
        assert!(f.dangling().is_empty(), "{:?}", f.runs);
        f.push_answer = Some(Pushed::Refused("protected branch".into()));
        let pass = r.scan_fake(&mut f);
        assert_eq!(pass.done[0].settled, Settled::Failed);
        assert!(matches!(&f.said.last().unwrap().1, Say::Kept(t) if t.contains("GitHub refused the push: protected branch")), "{:?}", f.said);
        assert_eq!(f.checks.last().unwrap().2, Some("action_required"));
        assert!(f.dangling().is_empty(), "{:?}", f.runs);
        // A push that fails outright, and a commit that could not be made, close it as well.
        f.push_answer = None;
        f.push_error = Some("GitHub did not answer".into());
        f.prs[0].head = "head1".into();
        r.mem.tried.clear();
        assert_eq!(r.scan_fake(&mut f).done[0].settled, Settled::Failed);
        assert!(f.dangling().is_empty(), "{:?}", f.runs);
        assert!(r.mem.sent.is_empty(), "nothing was pushed, so nothing waits to be tested");
    }

    #[test]
    fn a_dry_run_says_what_it_would_do_and_changes_nothing() {
        let mut f = world(&[]);
        let mut r = run(true);
        r.write = false;
        let pass = r.scan_fake(&mut f);
        assert_eq!(pass.said, vec!["#7: conflicts with `main`: would merge the base branch into it, settling `CHANGELOG.md`, `a.rs`".to_string()]);
        assert!(f.pushed.is_empty() && f.checks.is_empty() && f.said.is_empty() && pass.done.is_empty() && r.mem == Memory::default());
        f.prs[0].facts.draft = true;
        assert!(r.scan_fake(&mut f).said[0].contains("would not push into it: it is a draft"));
    }

    /// Three conflicting pull requests, 7, 8 and 9, listed in another order; the base and the heads of all of them are the same.
    fn three() -> Fake {
        let mut f = world(&[]);
        f.prs.clear();
        for n in [8, 9, 7] {
            f.prs.push(open(n, "head1"));
            f.branches.insert(format!("feature-{n}"), "head1".into());
        }
        f
    }

    #[test]
    fn at_most_so_many_are_worked_on_in_a_pass_the_lowest_number_first_whatever_the_order_of_the_list_and_the_rest_in_the_next() {
        let mut f = three();
        let mut r = run(true);
        r.per_pass = 2;
        r.scan_fake(&mut f);
        assert_eq!(f.pushed.iter().map(|p| p.0).collect::<Vec<_>>(), [7, 8], "by number, whatever order the list came in");
        r.now += 60;
        r.scan_fake(&mut f);
        assert_eq!(f.pushed.iter().map(|p| p.0).collect::<Vec<_>>(), [7, 8, 9]);
    }

    #[test]
    fn at_most_so_many_merge_commits_are_pushed_in_an_hour() {
        let mut f = three();
        let mut r = run(true);
        r.per_hour = 2;
        r.scan_fake(&mut f);
        r.now += 60;
        r.scan_fake(&mut f);
        assert_eq!(f.pushed.iter().map(|p| p.0).collect::<Vec<_>>(), [7, 8], "the third waits for the hour");
        assert!(r.mem.tried.get(&9).is_none(), "and is not marked as tried: it is the next one in");
        r.now += 3600;
        r.scan_fake(&mut f);
        assert_eq!(f.pushed.iter().map(|p| p.0).collect::<Vec<_>>(), [7, 8, 9]);
        let mut dry = run(true);
        dry.write = false;
        dry.per_pass = 1;
        let said = dry.scan_fake(&mut three()).said;
        assert!(said[1].contains("would wait") && said.len() == 3, "{said:?}");
    }

    #[test]
    fn a_pull_request_whose_last_pushed_merge_is_not_tested_yet_waits_for_it_and_says_so_once() {
        let mut f = world(&[]);
        let mut r = run(true);
        r.scan_fake(&mut f);
        let commit = f.pushed[0].1.clone();
        // The base moved again; the pull request is at the merge the queue pushed, whose checks are running.
        f.prs[0].head = commit.clone();
        f.running = Some(Some(true));
        r.now += 120;
        f.mem.commit_of("ours2", &["ours"], &[("CHANGELOG.md", "100644", "# Log\n\n- one\n- ours\n- more\n"), ("a.rs", "100644", "aO\n")]);
        f.base = "ours2".into();
        let before = (f.pushed.len(), f.mem.commits_made);
        let pass = r.scan_fake(&mut f);
        assert_eq!((f.pushed.len(), f.mem.commits_made), before);
        assert!(pass.done.is_empty());
        let n = f.said.len();
        assert!(matches!(&f.said.last().unwrap().1, Say::Kept(t) if t.contains("waiting for the checks of its last merge") && t.contains(&commit[..commit.len().min(7)])), "{:?}", f.said);
        assert!(f.checks.last().unwrap().1.starts_with("Waiting for the checks"), "{:?}", f.checks.last());
        r.now += 60;
        r.scan_fake(&mut f);
        assert_eq!(f.said.len(), n, "said once for this head and base");
        // Its checks ended: the next merge is pushed, and the comment of the wait is collapsed.
        f.running = Some(Some(false));
        r.scan_fake(&mut f);
        assert_eq!(f.pushed.len(), 2);
        assert!(f.said.iter().any(|(_, s, _)| matches!(s, Say::Collapse(_))), "{:?}", f.said);
    }

    #[test]
    fn a_pushed_merge_with_no_run_seen_is_waited_for_only_a_few_minutes() {
        let mut f = world(&[]);
        let mut r = run(true);
        r.scan_fake(&mut f);
        f.prs[0].head = f.pushed[0].1.clone();
        f.running = Some(None);
        f.mem.commit_of("ours2", &["ours"], &[("CHANGELOG.md", "100644", "# Log\n\n- one\n- ours\n- more\n"), ("a.rs", "100644", "aO\n")]);
        f.base = "ours2".into();
        r.now += 60;
        r.scan_fake(&mut f);
        assert_eq!(f.pushed.len(), 1, "no workflow run has started yet");
        r.now += UNTESTED_GRACE;
        r.scan_fake(&mut f);
        assert_eq!(f.pushed.len(), 2, "none is going to: a repository without checks is not stuck");
        // A new commit by the author is theirs to test: no question about runs is asked.
        let asked = f.asked_running;
        f.prs[0].head = "authors-own".into();
        r.mem.tried.clear();
        r.scan_fake(&mut f);
        assert_eq!(f.asked_running, asked);
    }

    #[test]
    fn what_was_tried_is_kept_for_every_labelled_pull_request_until_it_leaves_the_label() {
        let mut f = world(&[]);
        let mut r = run(true);
        r.scan_fake(&mut f);
        assert!(r.mem.tried.contains_key(&7) && r.mem.sent.contains_key(&7));
        // Fewer than the list asked for once: the list is the labelled ones, read to its end.
        f.prs[0].facts.mergeable = Mergeable::Mergeable;
        r.scan_fake(&mut f);
        assert!(r.mem.tried.contains_key(&7), "still labelled");
        f.prs.clear();
        r.scan_fake(&mut f);
        assert!(r.mem.tried.is_empty() && r.mem.sent.is_empty(), "it left the label");
        // (A read that failed or stopped early is never passed to the scan: see the runner's test.)
    }

    #[test]
    fn a_pull_request_whose_conflict_the_batch_already_settled_is_not_pushed_over() {
        let mut f = world(&[]);
        let mut r = run(true);
        let a = attempt(7, Outcome::Resolved { commit: "c".into() });
        let mut a = a;
        a.head = "head1".into();
        r.batch(&mut f, &[a]);
        r.scan_fake(&mut f);
        assert!(f.pushed.is_empty() && f.mem.commits_made == 0, "a push would restart the batch that carries the resolution");
        f.prs[0].head = "head2".into();
        f.mem.commit_of("head2", &["head1"], &[("CHANGELOG.md", "100644", "# Log\n\n- one\n- theirs\n"), ("a.rs", "100644", "aT\n")]);
        f.branches.insert("feature-7".into(), "head2".into());
        r.scan_fake(&mut f);
        assert_eq!(f.pushed.len(), 1, "a new head is a new try");
    }

    fn attempt(pr: u64, outcome: Outcome) -> Attempt {
        Attempt { pr, head: format!("h{pr}"), onto: "t".into(), base: "main".into(), lands: Lands::Batch, outcome, files: vec![crate::conflict::tree::FileResult { path: "Cargo.lock".into(), strategy: "lockfile".into(), by: "auto".into(), left: None }] }
    }

    #[test]
    fn an_attempt_made_in_a_batch_is_shown_on_the_pull_request_once_and_says_what_the_rules_did() {
        let mut f = Fake::default();
        let mut r = run(false);
        let mut a = attempt(5, Outcome::Resolved { commit: "c".into() });
        a.files.push(crate::conflict::tree::FileResult { path: "dist/app.js".into(), strategy: "theirs".into(), by: "rule 3".into(), left: None });
        let pass = r.batch(&mut f, &[a.clone()]);
        assert_eq!(f.checks, vec![("h5".to_string(), "Conflicts with `main`: the queue resolves them when merging".to_string(), Some("success"))]);
        let [(5, Say::Kept(t), None)] = &f.said[..] else { panic!("{:?}", f.said) };
        assert!(t.contains("`Cargo.lock`: merged by the `lockfile` strategy (auto)") && t.contains("`dist/app.js`: merged by the `theirs` strategy (rule 3); the changes `main` made to it were dropped"), "{t}");
        assert_eq!((pass.done[0].lands, pass.done[0].settled), (Lands::Batch, Settled::Resolved));
        // The same batch built again for the same state shows and records nothing new.
        assert!(r.batch(&mut f, &[a]).done.is_empty() && f.checks.len() == 1 && f.said.len() == 1);
        // A new commit to the pull request is a new attempt.
        let mut b = attempt(5, Outcome::Resolved { commit: "d".into() });
        b.head = "h5b".into();
        assert_eq!(r.batch(&mut f, &[b]).done.len(), 1);
        assert!(matches!(&f.said[1], (5, Say::Kept(_), Some(1))), "the kept comment is edited, not repeated: {:?}", f.said);
    }

    #[test]
    fn a_batch_that_left_a_file_says_the_queue_took_the_pull_request_out() {
        let mut f = Fake::default();
        let mut r = run(false);
        let mut a = attempt(6, Outcome::Left);
        a.files = vec![crate::conflict::tree::FileResult { path: "src/a.rs".into(), strategy: "manual".into(), by: "rule 0".into(), left: Some(crate::conflict::Left { code: LeftCode::Manual, why: "its rule says manual".into() }) }];
        r.batch(&mut f, &[a]);
        assert!(matches!(&f.said[..], [(6, Say::Kept(t), None)] if t.contains("add the `ready-to-merge` label again")), "{:?}", f.said);
        assert_eq!(r.mem.kept[&6], 1);
        let mut dry = run(false);
        dry.write = false;
        let mut g = Fake::default();
        let pass = dry.batch(&mut g, &[attempt(9, Outcome::Left)]);
        assert!(g.checks.is_empty() && pass.said[0].starts_with("#9: "));
    }

    #[test]
    fn a_batch_settles_a_conflict_with_the_batch_so_far_and_says_what_it_did() {
        let mut f = world(&[]);
        let rules = run(false).rules;
        let caps = Caps { max_files: 10, max_bytes: 1000 };
        let (a, commit) = in_batch(&mut f, &rules, caps, "main", 7, "head1", "ours").unwrap();
        let c = commit.expect("settled");
        assert_eq!((a.lands, a.pr, a.head.as_str(), a.onto.as_str()), (Lands::Batch, 7, "head1", "ours"));
        assert_eq!(a.outcome, Outcome::Resolved { commit: c.clone() });
        assert_eq!(f.mem.parents[&c], ["ours", "head1"]);
        assert_eq!(f.mem.text(&c, "CHANGELOG.md").unwrap(), "# Log\n\n- one\n- ours\n- theirs\n");
        // A file no rule covers: nothing is made, and the file is named.
        let (a, commit) = in_batch(&mut f, &rules[..1], caps, "main", 7, "head1", "ours").unwrap();
        assert!(commit.is_none() && a.outcome == Outcome::Left && a.files.iter().any(|x| x.path == "a.rs" && x.left.is_some()), "{a:?}");
        // Nothing the rules find to settle, and a merge that cannot be read, and one over the caps.
        let (a, _) = in_batch(&mut f, &rules, caps, "main", 7, "ours", "ours").unwrap();
        assert_eq!(a.outcome, Outcome::NothingToSettle);
        let (a, commit) = in_batch(&mut f, &rules, caps, "main", 7, "unknown", "ours").unwrap();
        assert!(commit.is_none() && matches!(a.outcome, Outcome::Failed { needs_person: false, .. }), "{a:?}");
        let (a, _) = in_batch(&mut f, &rules, Caps { max_files: 1, max_bytes: 1000 }, "main", 7, "head1", "ours").unwrap();
        assert!(matches!(a.outcome, Outcome::Failed { needs_person: true, .. }), "{a:?}");
    }

    #[test]
    fn what_could_not_be_written_is_reported_and_the_pass_goes_on() {
        struct Refusing(Fake);
        impl Objects for Refusing {
            fn merge_base(&mut self, a: &str, b: &str) -> Result<String, String> {
                self.0.merge_base(a, b)
            }
            fn files(&mut self, c: &str) -> Result<crate::conflict::tree::Files, String> {
                self.0.files(c)
            }
            fn blob(&mut self, s: &str) -> Result<Vec<u8>, String> {
                Objects::blob(&mut self.0, s)
            }
            fn tree(&mut self, o: &str, c: &[crate::conflict::tree::Change]) -> Result<String, String> {
                self.0.tree(o, c)
            }
            fn commit(&mut self, t: &str, p: &[String], m: &str) -> Result<String, String> {
                self.0.commit(t, p, m)
            }
        }
        impl Port for Refusing {
            fn base_sha(&mut self) -> Result<String, String> {
                self.0.base_sha()
            }
            fn guarded(&mut self, p: &Open) -> Result<Option<String>, String> {
                self.0.guarded(p)
            }
            fn running(&mut self, s: &str) -> Result<Option<bool>, String> {
                self.0.running(s)
            }
            fn push(&mut self, p: &Open, c: &str) -> Result<Pushed, String> {
                self.0.push(p, c)
            }
            fn check(&mut self, _: &str, _: &crate::conflict::report::Text, _: Option<u64>) -> Result<Option<u64>, String> {
                Err("check runs refused".into())
            }
            fn say(&mut self, _: u64, _: &Say, _: Option<u64>) -> Result<Option<u64>, String> {
                Err("comment refused".into())
            }
            fn requests(&self) -> u64 {
                self.0.requests()
            }
            fn persist(&mut self, m: &Memory) -> Result<(), String> {
                self.0.persist(m)
            }
            fn close(&mut self, o: &Owed, t: &crate::conflict::report::Text) -> Result<(), String> {
                self.0.close(o, t)
            }
        }
        impl Labelled for Refusing {
            fn labelled(&self) -> Vec<Open> {
                self.0.labelled()
            }
        }
        let mut f = Refusing(world(&[]));
        let pass = run(true).scan_fake(&mut f);
        assert_eq!(f.0.pushed.len(), 1, "the push was made");
        assert!(pass.errors.iter().any(|e| e.contains("check runs refused")) && pass.errors.iter().any(|e| e.contains("comment refused")), "{:?}", pass.errors);
        assert_eq!(pass.done.len(), 1);
    }

    /// The base branch moved on after the queue pushed its merge: `name` is the new commit.
    fn base_moves_on(f: &mut Fake, name: &str, after: &str) {
        f.mem.commit_of(name, &[after], &[("CHANGELOG.md", "100644", &format!("# Log\n\n- one\n- ours\n- {name}\n")), ("a.rs", "100644", "aO\n")]);
        f.base = name.into();
    }

    #[test]
    fn a_failure_that_may_pass_is_tried_again_after_a_growing_wait_and_not_for_ever() {
        let mut f = world(&[]);
        f.push_error = Some("GitHub did not answer".into());
        let mut r = run(true);
        let mut waits = Vec::new();
        for tries in 1..=4u32 {
            let (at, checks) = (r.now, f.checks.len());
            let pass = r.scan_fake(&mut f);
            assert_eq!(pass.done.len(), 1, "try {tries}");
            assert!(r.mem.tried.is_empty(), "a failure that may pass is not a pull request that was tried and left");
            let failure = r.mem.failed[&7].clone();
            assert_eq!(failure.tries, tries);
            waits.push(failure.next - at);
            let title = f.checks.last().unwrap().1.clone();
            assert!(title.contains(&format!("try {tries} of 5")) && title.contains("It tries again in"), "{title}");
            // Not before its wait is over, and then again.
            let after_first = f.checks.len();
            r.now = failure.next - 1;
            r.scan_fake(&mut f);
            assert_eq!(f.checks.len(), after_first, "waits: {checks}");
            r.now = failure.next;
        }
        assert_eq!(waits, [60, 120, 240, 480]);
        assert_eq!(f.checks.last().unwrap().2, Some("neutral"), "it is not for a person yet");
        // The fifth failure in a row is the last: it is said so, and a person is asked.
        let pass = r.scan_fake(&mut f);
        assert_eq!(pass.done[0].settled, Settled::Failed);
        assert!(r.mem.failed.is_empty() && r.mem.tried.contains_key(&7));
        let last = f.checks.last().unwrap().clone();
        assert!(last.1.contains("failed 5 times in a row") && last.2 == Some("action_required"), "{last:?}");
        let n = f.checks.len();
        r.now += 100_000;
        r.scan_fake(&mut f);
        assert_eq!(f.checks.len(), n, "nothing more is tried for this head and this base commit");
        // A new commit from the author starts it again from the first try.
        f.mem.commit_of("head2", &["head1"], &[("CHANGELOG.md", "100644", "# Log\n\n- one\n- theirs\n"), ("a.rs", "100644", "aT\n")]);
        f.prs[0].head = "head2".into();
        f.branches.insert("feature-7".into(), "head2".into());
        r.scan_fake(&mut f);
        assert_eq!(r.mem.failed[&7].tries, 1);
    }

    #[test]
    fn a_failure_that_passes_clears_what_was_counted_and_pushes() {
        let mut f = world(&[]);
        f.push_error = Some("GitHub did not answer".into());
        let mut r = run(true);
        r.scan_fake(&mut f);
        assert_eq!(r.mem.failed[&7].tries, 1);
        f.push_error = None;
        r.now += 60;
        r.scan_fake(&mut f);
        assert_eq!(f.pushed.len(), 1);
        assert!(r.mem.failed.is_empty() && r.mem.tried.contains_key(&7) && r.mem.sent.contains_key(&7));
    }

    #[test]
    fn checks_that_never_end_are_waited_for_as_long_as_the_queues_own_limit_and_then_said_once_and_left() {
        let mut f = world(&[]);
        let mut r = run(true);
        r.ci_limit = 3600;
        r.scan_fake(&mut f);
        let commit = f.pushed[0].1.clone();
        f.prs[0].head = commit;
        f.running = Some(Some(true));
        base_moves_on(&mut f, "ours2", "ours");
        r.now += 3599;
        r.scan_fake(&mut f);
        assert_eq!(f.pushed.len(), 1, "within the limit it waits");
        // The limit is reached: said, and the pull request is looked at on its merits again.
        f.guard = Some(Err("the rules could not be read".into()));
        r.now += 1;
        let n = f.checks.len();
        r.scan_fake(&mut f);
        r.scan_fake(&mut f);
        let slow: Vec<_> = f.checks[n..].iter().filter(|c| c.1.contains("still running")).collect();
        assert_eq!(slow.len(), 1, "said once: {:?}", f.checks);
        assert!(f.said.iter().any(|(_, s, _)| matches!(s, Say::Kept(t) if t.contains("60 minutes") && t.contains("timeout_secs"))), "{:?}", f.said);
        f.guard = None;
        r.scan_fake(&mut f);
        assert_eq!(f.pushed.len(), 2, "it moved on");
        // No limit at all (0) is a long one, not for ever.
        let mut g = world(&[]);
        let mut r0 = run(true);
        r0.ci_limit = 0;
        r0.scan_fake(&mut g);
        g.prs[0].head = g.pushed[0].1.clone();
        g.running = Some(Some(true));
        base_moves_on(&mut g, "ours2", "ours");
        r0.now += 6 * 3600 - 1;
        r0.scan_fake(&mut g);
        assert_eq!(g.pushed.len(), 1);
        r0.now += 1;
        r0.scan_fake(&mut g);
        assert_eq!(g.pushed.len(), 2);
    }

    #[test]
    fn a_branch_seen_to_start_no_run_is_remembered_so_and_not_waited_on_or_asked_about_again() {
        let mut f = world(&[]);
        let mut r = run(true);
        // Three merges into one branch in a few minutes: the bound on pushes into one branch is not what this is about.
        r.per_pr_hour = 10;
        r.scan_fake(&mut f);
        f.prs[0].head = f.pushed[0].1.clone();
        f.running = Some(None);
        base_moves_on(&mut f, "ours2", "ours");
        r.now += UNTESTED_GRACE + 1;
        let n = f.checks.len();
        r.scan_fake(&mut f);
        assert!(f.checks[n..].iter().any(|c| c.1.starts_with("No checks ran on the last merge")), "{:?}", f.checks);
        assert_eq!(f.pushed.len(), 2, "no run is going to start: it is not stuck");
        assert_eq!(r.mem.no_ci.get(&7), Some(&f.pushed[1].1), "the branch is known at the commit it was pushed to last");
        // The next merge into it is not waited on, and nothing is asked about its runs.
        f.prs[0].head = f.pushed[1].1.clone();
        base_moves_on(&mut f, "ours3", "ours2");
        r.now += 10;
        let asked = f.asked_running;
        r.scan_fake(&mut f);
        assert_eq!((f.pushed.len(), f.asked_running), (3, asked));
        // Somebody else's commit ends what was seen of it.
        f.prs[0].head = "authors-own".into();
        r.scan_fake(&mut f);
        assert!(r.mem.no_ci.is_empty());
    }

    /// Pull requests that would be pushed into if they conflict (7, 8), one that never is (9, a draft), and one that merges (10).
    fn mixed() -> Fake {
        let mut f = world(&[]);
        f.prs = vec![open(7, "head1"), open(8, "head1"), open(9, "head1"), open(10, "head1")];
        f.prs[2].facts.draft = true;
        f.prs[3].facts.mergeable = Mergeable::Mergeable;
        for n in [8, 9, 10] {
            f.branches.insert(format!("feature-{n}"), "head1".into());
        }
        f
    }

    #[test]
    fn the_merge_is_asked_of_github_only_for_the_pull_requests_the_pass_would_push_into_in_one_question_and_the_rest_are_left_alone() {
        let mut f = mixed();
        let mut r = run(true);
        r.per_pass = 1;
        let pass = r.scan_fake(&mut f);
        assert_eq!(f.asked, [vec![7, 8, 10]], "a draft is never pushed into, so GitHub is not asked about it; the others in one question, by number");
        assert_eq!(f.pushed.iter().map(|p| p.0).collect::<Vec<_>>(), [7], "{pass:?}");
        // A pass that pushes nothing (no pushes at all) asks nothing.
        let mut quiet = mixed();
        let mut off = run(false);
        off.scan_fake(&mut quiet);
        assert!(quiet.asked.is_empty());
        // A dry run says what it would do for every one that conflicts, so it asks about all.
        let mut dry = run(true);
        dry.write = false;
        let mut f = mixed();
        let said = dry.scan_fake(&mut f).said;
        assert_eq!(f.asked, [vec![7, 8, 9, 10]]);
        assert!(said.iter().any(|s| s.starts_with("#9: conflicts with `main`, and the queue would not push into it")), "{said:?}");
    }

    #[test]
    fn what_github_said_of_a_merge_is_not_asked_again_while_the_head_and_the_base_stand() {
        let mut f = mixed();
        let mut r = run(true);
        r.scan_fake(&mut f);
        let looked = |c: bool| Looked { head: "head1".into(), onto: "ours".into(), conflicting: c };
        assert_eq!((r.mem.seen[&7].clone(), r.mem.seen[&10].clone(), r.mem.seen.contains_key(&9)), (looked(true), looked(false), false), "{:?}", r.mem.seen);
        f.asked.clear();
        r.now += 60;
        r.scan_fake(&mut f);
        assert!(f.asked.is_empty(), "an unchanged pass asks nothing: {:?}", f.asked);
        // The base moved: it is asked about again, and what it said before is what it said at that base.
        f.base = "ours2".into();
        r.now += 60;
        r.scan_fake(&mut f);
        assert!(f.asked.last().is_some_and(|q| q.contains(&10)), "{:?}", f.asked);
        assert_eq!(r.mem.seen[&10].onto, "ours2");
        // So did the head of the pull request: the answer was for the other one.
        f.prs[3].head = "head9".into();
        f.asked.clear();
        r.now += 60;
        r.scan_fake(&mut f);
        assert_eq!(f.asked, [vec![10]], "only the one that changed");
        // It conflicts now: that is remembered too, and it is worked on.
        f.says.insert(10, Mergeable::Conflicting);
        f.prs[3].head = "head10".into();
        f.branches.insert("feature-10".into(), "head10".into());
        r.now += 60;
        r.scan_fake(&mut f);
        assert!(r.mem.seen[&10].conflicting);
        // One that leaves the label is dropped from what is kept.
        f.prs.retain(|o| o.number != 10);
        r.now += 60;
        r.scan_fake(&mut f);
        assert!(!r.mem.seen.contains_key(&10), "{:?}", r.mem.seen);
        // What is only known for this run is not written down.
        assert!(!serde_json::to_string(&r.mem).unwrap().contains("seen"));
    }

    #[test]
    fn a_merge_github_has_not_worked_out_yet_is_asked_again_on_the_next_pass_and_a_dry_run_remembers_nothing() {
        let mut f = mixed();
        f.says.insert(7, Mergeable::Unknown);
        f.says.insert(8, Mergeable::Unknown);
        let mut r = run(true);
        r.scan_fake(&mut f);
        assert!(f.pushed.is_empty(), "nothing is pushed on what is not known: {:?}", f.pushed);
        assert!(!r.mem.tried.contains_key(&7), "and it is not marked as tried");
        f.asked.clear();
        f.says.remove(&7);
        r.now += 60;
        r.scan_fake(&mut f);
        assert_eq!(f.asked[0], [7, 8], "the ones that were unknown are asked again");
        assert_eq!(f.pushed.iter().map(|p| p.0).collect::<Vec<_>>(), [7]);
        let mut f = mixed();
        let mut dry = run(true);
        dry.write = false;
        dry.scan_fake(&mut f);
        assert!(dry.mem == Memory::default(), "a dry run keeps nothing, not even what merges");
    }

    #[test]
    fn a_question_about_merges_that_fails_is_an_error_and_the_pass_pushes_nothing_and_forgets_nothing() {
        let mut f = mixed();
        f.says_error = Some("GitHub said no".into());
        let mut r = run(true);
        r.mem.tried.insert(7, Tried { head: "old".into(), onto: "o".into() });
        let before = r.mem.clone();
        let pass = r.scan_fake(&mut f);
        assert!(pass.errors.iter().any(|e| e.contains("could not be read") && e.contains("GitHub said no")), "{:?}", pass.errors);
        assert!(f.pushed.is_empty());
        assert_eq!(r.mem, before, "what is kept for a pull request on the list is kept");
    }

    #[test]
    fn a_pass_sends_no_more_requests_than_its_budget_and_what_is_left_waits_for_the_next_pass_in_order() {
        let mut one = three();
        let mut probe = run(true);
        probe.per_pass = 1;
        probe.scan_fake(&mut one);
        let cost = one.requests();
        assert!(cost > 10, "a pull request costs requests: {cost}");
        let mut f = three();
        let mut r = run(true);
        r.budget = cost;
        let pass = r.scan_fake(&mut f);
        assert_eq!(f.pushed.iter().map(|p| p.0).collect::<Vec<_>>(), [7], "the budget is used up by the first");
        assert!(pass.said.iter().any(|l| l.starts_with("2 pull requests wait for the next pass") && l.contains("conflict_requests_per_pass")), "{:?}", pass.said);
        assert!(!r.mem.tried.contains_key(&8) && !r.mem.tried.contains_key(&9), "what waits is not marked as tried");
        r.now += 60;
        r.scan_fake(&mut f);
        r.now += 60;
        r.scan_fake(&mut f);
        assert_eq!(f.pushed.iter().map(|p| p.0).collect::<Vec<_>>(), [7, 8, 9], "in the order of their numbers");
        // A budget of a single request still starts one: work moves.
        let mut g = three();
        let mut tight = run(true);
        tight.budget = 1;
        let list = g.labelled();
        tight.scan(&mut g, &list);
        assert_eq!(g.pushed.len(), 1);
        // A budget that is big enough changes nothing: all three go in one pass.
        let mut h = three();
        let mut roomy = run(true);
        roomy.per_pass = 3;
        roomy.budget = 10_000;
        roomy.scan_fake(&mut h);
        assert_eq!(h.pushed.len(), 3);
    }

    #[test]
    fn the_id_of_a_check_left_in_progress_is_written_down_before_the_push_and_closed_when_the_queue_starts_again() {
        let mut f = world(&[]);
        let mut r = run(true);
        r.scan_fake(&mut f);
        let id = f.runs.iter().position(|x| x.sha == "head1").expect("the check opened on the head") as u64;
        // Written down as soon as the check is opened, before anything is pushed; again once the push is made.
        let first = f.persisted.iter().position(|m| m.owed.contains_key(&7)).expect("the check was written down");
        assert_eq!(f.persisted[first].owed[&7], Owed { sha: "head1".into(), id });
        assert!(f.persisted[first].sent.is_empty(), "before the push");
        assert!(f.persisted.iter().any(|m| m.owed.contains_key(&7) && m.sent.contains_key(&7)), "the push is on disk before its check is finished");
        assert!(f.persisted.last().unwrap().owed.is_empty(), "finished: nothing is owed");
        // The queue stopped after the first of those: a new one closes the check.
        let mut g = Fake::default();
        g.runs.push(Run1 { sha: "head1".into(), conclusion: None });
        let mut again = run(true);
        again.mem = f.persisted[first].clone();
        again.mem.owed.insert(7, Owed { sha: "head1".into(), id: 0 });
        let mut pass = Pass::default();
        again.close_owed(&mut g, &mut pass);
        assert_eq!((g.closed.clone(), g.runs[0].conclusion), (vec![0], Some("neutral")));
        assert!(again.mem.owed.is_empty() && g.persisted.last().unwrap().owed.is_empty() && pass.errors.is_empty());
        again.close_owed(&mut g, &mut pass);
        assert_eq!(g.closed.len(), 1, "once");
    }

    #[test]
    fn a_check_that_could_not_be_closed_is_still_owed_and_closed_on_a_later_pass() {
        let mut g = Fake::default();
        g.runs.push(Run1 { sha: "h".into(), conclusion: None });
        g.close_error = Some("502".into());
        let mut r = run(true);
        r.mem.owed.insert(7, Owed { sha: "h".into(), id: 0 });
        let mut pass = Pass::default();
        r.close_owed(&mut g, &mut pass);
        assert!(pass.errors[0].contains("#7") && pass.errors[0].contains("502") && r.mem.owed.len() == 1, "{:?}", pass.errors);
        g.close_error = None;
        r.close_owed(&mut g, &mut pass);
        assert!(r.mem.owed.is_empty() && g.closed == [0]);
        // A dry run closes nothing.
        let mut dry = run(true);
        dry.write = false;
        dry.mem.owed.insert(7, Owed { sha: "h".into(), id: 0 });
        dry.close_owed(&mut g, &mut pass);
        assert_eq!((g.closed.len(), dry.mem.owed.len()), (1, 1));
    }

    #[test]
    fn nothing_is_evicted_while_a_pull_request_carries_the_label_and_what_leaves_it_is_dropped() {
        let mut f = Fake::default();
        let mut r = run(true);
        for n in 1..=700u64 {
            let mut o = open(n, "h");
            o.facts.mergeable = Mergeable::Unknown;
            f.prs.push(o);
            r.mem.tried.insert(n, Tried { head: "h".into(), onto: "ours".into() });
            r.mem.sent.insert(n, Sent { commit: "c".into(), at: 1 });
            r.mem.waiting.insert(n, "w".into());
        }
        // Six hundred attempts shown while batches were built: none is evicted for the next.
        let attempts: Vec<Attempt> = (1..=600).map(|n| attempt(n, Outcome::Resolved { commit: "c".into() })).collect();
        r.batch(&mut f, &attempts);
        assert_eq!((r.mem.shown.len(), r.mem.kept.len()), (600, 600));
        r.scan_fake(&mut f);
        assert_eq!((r.mem.tried.len(), r.mem.sent.len(), r.mem.waiting.len(), r.mem.shown.len(), r.mem.kept.len()), (700, 700, 700, 600, 600));
        assert!(r.mem.tried.contains_key(&1) && r.mem.sent.contains_key(&1), "the oldest are the ones an eviction would take, and the ones that would be pushed into twice");
        // Three leave the label: those, and only those, are dropped.
        f.prs.retain(|o| o.number > 3);
        r.scan_fake(&mut f);
        assert_eq!((r.mem.tried.len(), r.mem.sent.len(), r.mem.waiting.len(), r.mem.shown.len(), r.mem.kept.len()), (697, 697, 697, 597, 597));
        assert!(!r.mem.tried.contains_key(&3) && r.mem.tried.contains_key(&4));
    }

    #[test]
    fn only_the_labelled_pull_requests_of_this_base_are_looked_at_and_a_head_from_the_queues_own_branches_is_refused() {
        let mut f = world(&[]);
        let mut r = run(true);
        f.prs[0].base = "release".into();
        r.mem.tried.insert(7, Tried { head: "x".into(), onto: "y".into() });
        let pass = r.scan_fake(&mut f);
        assert!(f.pushed.is_empty() && pass.done.is_empty(), "another base is another queue's");
        assert!(r.mem.tried.is_empty(), "and what was kept for it is not this queue's to keep");
        f.prs[0].base = "main".into();
        f.prs[0].facts.own_branch = true;
        r.write = false;
        let said = r.scan_fake(&mut f).said;
        assert!(said[0].contains("would not push into it: its head branch is one of the queue's own build or test branches"), "{said:?}");
        r.write = true;
        r.scan_fake(&mut f);
        assert!(f.pushed.is_empty());
    }

    #[test]
    fn a_head_with_a_file_that_ran_over_its_time_is_left_once_and_not_settled_again_until_it_or_the_base_moves() {
        let mut f = world(&[]);
        let mut r = run(true);
        // Its file takes longer than the time one file is given.
        let pass = crate::conflict::guard::with_file_time(std::time::Duration::ZERO, || r.scan_fake(&mut f));
        assert!(f.pushed.is_empty() && pass.done.len() == 1, "{pass:?}");
        let files = &f.checks.last().unwrap().1;
        assert!(files.contains("1 file still conflicts") || files.contains("still conflict"), "{files}");
        assert_eq!(r.mem.tried[&7], Tried { head: "head1".into(), onto: "ours".into() }, "it is remembered where it survives a restart");
        assert_eq!(f.persisted.last().unwrap().tried[&7], r.mem.tried[&7]);
        // The same head on the same base is not settled again, whatever the time now is: no file is read.
        let before = f.sent;
        let again = r.scan_fake(&mut f);
        assert!(again.done.is_empty() && f.pushed.is_empty(), "{again:?}");
        assert!(f.sent - before <= 1, "only the base was asked after it: {} requests", f.sent - before);
        // A new commit to the base is a new try, and this time the file is settled.
        f.base = "ours2".into();
        f.mem.commit_of("ours2", &["ours"], &[("CHANGELOG.md", "100644", "# Log\n\n- one\n- ours\n"), ("a.rs", "100644", "aO\n")]);
        r.now += 120;
        // The two settlings that ran over their time end by themselves; a pass started before they have is told to wait.
        let (stuck, end) = (crate::conflict::guard::Stuck::global(), std::time::Instant::now());
        while stuck.alive() > 0 && end.elapsed() < std::time::Duration::from_secs(10) {
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        let third = r.scan_fake(&mut f);
        assert_eq!(third.done.len(), 1, "{third:?}");
    }

    #[test]
    fn a_file_left_for_its_time_is_reported_as_too_slow_and_not_as_a_conflict_the_author_made() {
        let mut f = world(&[]);
        let mut r = run(true);
        let pass = crate::conflict::guard::with_file_time(std::time::Duration::ZERO, || r.scan_fake(&mut f));
        let seen = &pass.done[0].files;
        assert!(seen.iter().any(|s| s.left == Some(LeftCode::TooSlow)), "{seen:?}");
    }

    #[test]
    fn once_the_time_of_a_pass_is_spent_no_further_pull_request_is_started_and_the_rest_waits_in_order() {
        use crate::conflict::guard::Clock;
        let mut f = world(&[]);
        // Two pull requests whose head is the same: both conflict.
        f.prs = vec![open(7, "head1"), open(8, "head1")];
        let clock = Clock::new(std::time::Duration::from_secs(20));
        f.clock = Some(clock.clone());
        let mut r = run(true);
        r.per_pass = 5;
        // The first takes what the pass has.
        clock.add(std::time::Duration::from_secs(20));
        let pass = r.scan_fake(&mut f);
        assert_eq!(f.pushed.len(), 1, "one is always started: {pass:?}");
        assert_eq!(f.pushed[0].0, 7, "lowest number first");
        assert!(pass.said.iter().any(|s| s.contains("1 pull requests wait for the next pass") && s.contains("conflict_seconds_per_pass")), "{:?}", pass.said);
        // The next pass (the clock starts again) does the one that waited.
        clock.reset();
        r.now += 61;
        r.scan_fake(&mut f);
        assert_eq!(f.pushed.iter().map(|p| p.0).collect::<Vec<_>>(), [7, 8]);
    }

    #[test]
    fn the_files_of_one_pull_request_are_left_once_they_took_as_long_to_settle_as_a_pass_gives_all_of_them() {
        use crate::conflict::guard::Clock;
        let mut f = world(&[]);
        f.clock = Some(Clock::new(std::time::Duration::ZERO));
        let mut r = run(true);
        let pass = r.scan_fake(&mut f);
        assert!(f.pushed.is_empty(), "{pass:?}");
        let seen = &pass.done[0].files;
        assert!(seen.iter().all(|s| s.left == Some(LeftCode::TooSlow)), "{seen:?}");
    }

    #[test]
    fn a_pull_request_that_cannot_be_settled_now_because_settlings_are_still_running_over_waits_and_is_not_blamed() {
        let mut f = world(&[]);
        // Two settlings that ran over their time and have not ended: the places of this repository are taken.
        let stuck = crate::conflict::guard::Stuck::global().place("", crate::conflict::guard::STUCK_MAX);
        let (release, wait) = std::sync::mpsc::channel::<()>();
        let wait = std::sync::Arc::new(std::sync::Mutex::new(wait));
        for _ in 0..crate::conflict::guard::STUCK_MAX {
            let w = wait.clone();
            let _ = crate::conflict::guard::run_in(&stuck, std::time::Duration::from_millis(10), crate::conflict::guard::STACK, move || {
                let _ = w.lock().map(|r| r.recv());
            });
        }
        assert_eq!(stuck.alive(), crate::conflict::guard::STUCK_MAX);
        let mut r = run(true);
        let pass = r.scan_fake(&mut f);
        assert!(f.pushed.is_empty() && pass.done.is_empty() && f.checks.iter().all(|c| !c.1.contains("conflict")), "nothing is said to the author: {pass:?} {:?}", f.checks);
        assert!(r.mem.tried.is_empty() && r.mem.failed.is_empty(), "and nothing is remembered as tried");
        assert!(pass.said.iter().any(|s| s.contains("waits for a later pass")), "{:?}", pass.said);
        // The batch path: not an attempt that takes the pull request out, but a build that is made again.
        let rules = r.rules.clone();
        let e = in_batch(&mut f, &rules, Caps { max_files: 10, max_bytes: 1000 }, "main", 7, "head1", "ours").unwrap_err();
        assert!(e.contains("waits for a later pass"), "{e}");
        drop(release);
        let end = std::time::Instant::now();
        while stuck.alive() > 0 && end.elapsed() < std::time::Duration::from_secs(5) {
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        let pass = r.scan_fake(&mut f);
        assert_eq!(f.pushed.len(), 1, "it is settled once they have ended: {pass:?}");
    }

    #[test]
    fn a_batch_does_not_start_a_conflict_once_the_time_of_the_pass_is_spent() {
        use crate::conflict::guard::Clock;
        let mut f = world(&[]);
        let clock = Clock::new(std::time::Duration::from_secs(1));
        f.clock = Some(clock.clone());
        clock.add(std::time::Duration::from_secs(2));
        let rules = run(false).rules;
        let e = in_batch(&mut f, &rules, Caps { max_files: 10, max_bytes: 1000 }, "main", 7, "head1", "ours").unwrap_err();
        assert!(e.contains("is spent") && e.contains("#7"), "{e}");
        clock.reset();
        assert!(in_batch(&mut f, &rules, Caps { max_files: 10, max_bytes: 1000 }, "main", 7, "head1", "ours").is_ok());
    }

    #[test]
    fn a_pull_request_the_queue_holds_back_is_not_pushed_into_and_nothing_is_remembered_of_it_so_it_is_when_the_hold_lifts() {
        let mut f = world(&[]);
        f.holding.insert(7, "the merge queue is paused: incident".into());
        let mut r = run(true);
        let pass = r.scan_fake(&mut f);
        assert!(f.pushed.is_empty() && f.checks.is_empty() && f.said.is_empty() && f.persisted.iter().all(|m| m.tried.is_empty()), "{pass:?}");
        assert_eq!(pass.said, ["#7: conflicts with `main`: waits, the queue holds it back: the merge queue is paused: incident"]);
        assert_eq!(f.asked_holds, vec![vec![7]], "asked once, of the pull request the pass would push into");
        assert!(r.mem.tried.is_empty() && r.mem.sent.is_empty() && r.mem.hour.is_empty() && r.mem.failed.is_empty(), "a hold is nothing that happened to the pull request");
        // The queue is resumed: the same pull request is pushed into at once, without waiting for anything else to change.
        f.holding.clear();
        r.now += 60;
        let pass = r.scan_fake(&mut f);
        assert_eq!(f.pushed.len(), 1, "{pass:?}");
        assert!(pass.said.is_empty(), "{pass:?}");
    }

    #[test]
    fn only_the_pull_requests_a_freeze_names_are_held_back_and_the_others_are_pushed_into() {
        let mut f = three();
        f.holding.insert(8, "frozen: release (until someone removes the freeze)".into());
        let mut r = run(true);
        let pass = r.scan_fake(&mut f);
        assert_eq!(f.asked_holds, vec![vec![7, 8, 9]]);
        assert_eq!(f.pushed.iter().map(|p| p.0).collect::<Vec<_>>(), [7, 9], "{pass:?}");
        assert!(pass.said.iter().any(|s| s.starts_with("#8:") && s.contains("frozen: release")), "{pass:?}");
    }

    #[test]
    fn a_dry_run_says_what_the_queues_rules_hold_back_and_asks_them_for_every_conflicting_pull_request() {
        let mut f = world(&[]);
        f.holding.insert(7, "the merge queue is paused: incident".into());
        let mut r = Run::new("main", "ready-to-merge", false);
        r.push = true;
        r.now = 1_000;
        let pass = r.scan_fake(&mut f);
        assert_eq!(pass.said, ["#7: conflicts with `main`: would wait, the queue holds it back: the merge queue is paused: incident"]);
        assert!(f.pushed.is_empty() && f.persisted.is_empty());
    }

    #[test]
    fn the_rules_are_asked_only_when_the_pass_would_push_somewhere() {
        // A pull request that merges cleanly, one the queue may not push into (a draft): nothing to hold back, nothing asked.
        let mut f = world(&[]);
        f.prs[0].facts.mergeable = Mergeable::Mergeable;
        let mut r = run(true);
        r.scan_fake(&mut f);
        let mut f = world(&[]);
        f.prs[0].facts.draft = true;
        r.mem = Memory::default();
        r.scan_fake(&mut f);
        assert!(f.asked_holds.is_empty(), "{:?}", f.asked_holds);
    }

    #[test]
    fn a_pause_made_while_the_files_were_being_settled_stops_the_push_at_the_last_look_and_leaves_no_trace() {
        let mut f = world(&[]);
        f.holding_now = Some("the merge queue is paused: deploy".into());
        let mut r = run(true);
        let pass = r.scan_fake(&mut f);
        assert!(f.pushed.is_empty() && f.checks.is_empty() && f.said.is_empty(), "no check was opened and nothing was said to the author: {pass:?}");
        assert_eq!(pass.said, ["#7: conflicts with `main`: not pushed now, the queue holds it back: the merge queue is paused: deploy"]);
        assert!(r.mem.tried.is_empty() && r.mem.sent.is_empty() && r.mem.owed.is_empty() && r.mem.hour.is_empty(), "{:?}", r.mem);
        f.holding_now = None;
        r.now += 60;
        r.scan_fake(&mut f);
        assert_eq!(f.pushed.len(), 1);
    }

    #[test]
    fn a_pause_made_after_the_first_look_holds_the_push_at_the_branch_update_and_leaves_nothing_remembered_and_no_check_open() {
        let mut f = world(&[]);
        f.push_answer = Some(Pushed::Held("the merge queue is paused: deploy".into()));
        let mut r = run(true);
        let pass = r.scan_fake(&mut f);
        assert!(pass.done.is_empty(), "it is not an attempt that ended: {pass:?}");
        assert_eq!(pass.said, ["#7: conflicts with `main`: waits, the queue holds it back (the merge commit made is left on no branch): the merge queue is paused: deploy"]);
        assert!(r.mem.tried.is_empty() && r.mem.sent.is_empty() && r.mem.hour.is_empty() && r.mem.owed.is_empty() && r.mem.failed.is_empty(), "{:?}", r.mem);
        assert!(f.said.is_empty(), "the author is told nothing: {:?}", f.said);
        let last = f.checks.last().unwrap();
        assert_eq!(last.2, Some("neutral"), "the check opened for the push is finished: {:?}", f.checks);
        assert!(f.dangling().is_empty(), "{:?}", f.runs);
        // The hold lifts: the next pass pushes, without anything else having changed.
        f.push_answer = None;
        r.now += 60;
        let pass = r.scan_fake(&mut f);
        assert_eq!(pass.done.len(), 1, "{pass:?}");
        assert_eq!(f.pushed.len(), 1);
    }

    #[test]
    fn while_what_was_remembered_could_not_be_read_nothing_is_pushed_and_afterwards_it_is() {
        let mut f = world(&[]);
        let mut r = run(true);
        r.mem.hold_until = r.now + crate::conflict::memory::HOLD;
        let pass = r.scan_fake(&mut f);
        assert!(f.pushed.is_empty() && pass.done.is_empty() && f.sent == 0, "{pass:?}");
        assert!(pass.said.iter().any(|s| s.contains("held for another 60 min")), "{:?}", pass.said);
        r.now += crate::conflict::memory::HOLD;
        r.scan_fake(&mut f);
        assert_eq!(f.pushed.len(), 1, "an hour later it goes on");
    }

    #[test]
    fn a_start_from_nothing_finishes_the_checks_an_earlier_run_left_in_progress_on_the_labelled_heads_and_only_those() {
        let mut f = world(&[]);
        f.runs.push(Run1 { sha: "head1".into(), conclusion: None }); // 0: left open on the head
        f.runs.push(Run1 { sha: "head1".into(), conclusion: Some("success") }); // 1: ended
        f.runs.push(Run1 { sha: "elsewhere".into(), conclusion: None }); // 2: on no head of a labelled pull request
        f.runs.push(Run1 { sha: "head1".into(), conclusion: None }); // 3: memory owns it
        let mut r = run(true);
        r.sweep = true;
        r.mem.owed.insert(8, Owed { sha: "head1".into(), id: 3 });
        r.scan_fake(&mut f);
        assert_eq!(f.closed, [0], "only the one nothing owns, on a head");
        assert!(f.runs[0].conclusion.is_some() && f.runs[1].conclusion == Some("success") && f.runs[2].conclusion.is_none() && f.runs[3].conclusion.is_none());
        assert!(r.mem.sweep.is_empty());
        assert_eq!(f.listed, ["head1"]);
        // Once: the next pass looks at no check.
        r.now += 120;
        r.scan_fake(&mut f);
        assert_eq!(f.listed, ["head1"]);
    }

    #[test]
    fn a_pass_that_did_not_start_from_nothing_looks_at_no_check() {
        let mut f = world(&[]);
        f.runs.push(Run1 { sha: "head1".into(), conclusion: None });
        let mut r = run(true);
        r.scan_fake(&mut f);
        assert!(f.listed.is_empty() && f.closed.is_empty(), "{:?} {:?}", f.listed, f.closed);
    }

    #[test]
    fn the_look_for_checks_left_open_goes_on_while_pushes_are_held() {
        let mut f = world(&[]);
        f.runs.push(Run1 { sha: "head1".into(), conclusion: None });
        let mut r = run(true);
        r.sweep = true;
        r.mem.hold_until = r.now + crate::conflict::memory::HOLD;
        r.scan_fake(&mut f);
        assert!(f.pushed.is_empty() && f.closed == [0], "held, and still finished: {:?} {:?}", f.pushed, f.closed);
    }

    #[test]
    fn the_look_for_checks_left_open_costs_requests_like_the_rest_and_what_does_not_fit_waits_for_the_next_pass_and_a_restart() {
        let mut f = world(&[]);
        f.prs = vec![open(7, "head1"), open(8, "head2"), open(9, "head3")];
        for sha in ["head1", "head2", "head3"] {
            f.runs.push(Run1 { sha: sha.into(), conclusion: None });
        }
        let mut r = run(false);
        r.sweep = true;
        // A pass sends 2 requests: the first pull request is looked at (a list and a close), the others wait.
        r.budget = 2;
        r.scan_fake(&mut f);
        assert_eq!((f.closed.clone(), r.mem.sweep.iter().copied().collect::<Vec<_>>()), (vec![0], vec![8, 9]), "lowest number first");
        assert_eq!(f.persisted.last().unwrap().sweep.len(), 2, "what is left is on disk: a restart goes on with it");
        // A restart: no longer from nothing, the memory says what is left.
        let mut again = run(false);
        again.mem = f.persisted.last().unwrap().clone();
        again.budget = 2;
        again.scan_fake(&mut f);
        assert_eq!(f.closed, [0, 1]);
        again.scan_fake(&mut f);
        assert_eq!(f.closed, [0, 1, 2]);
        assert!(again.mem.sweep.is_empty());
        // A pull request that left the label is not looked at.
        let mut third = run(false);
        third.mem.sweep = [7, 99].into_iter().collect();
        third.scan_fake(&mut f);
        assert!(third.mem.sweep.is_empty(), "99 is not labelled any more");
    }
}
