//! The tests of the queue, by concern. `Fake` is a repository in memory shared by all of them.
use super::*;
use std::collections::{HashMap, HashSet};

/// The interval the tests poll at.
const POLL_SECS: u64 = 30;

/// Look every poll interval from the last look up to (not including) `to`: a queue that looks all
/// the time, as a limit counts only time the queue could look.
fn poll(st: &mut State, hub: &mut Fake, lim: &Limits, to: u64) {
    let mut t = st.seen_at.unwrap_or(0) + POLL_SECS;
    while t < to {
        step(st, hub, lim, t).unwrap();
        t += POLL_SECS;
    }
}

/// A repository in memory: a commit is the set of pull requests merged into it.
#[derive(Default)]
struct Fake {
    /// `runs` fails: GitHub cannot be read.
    fail_runs: bool,
    /// GitHub's rate limit holds every call back (text of the stop).
    stopped: Option<String>,
    ready: Vec<u64>,
    own_checks: HashMap<u64, Verdict>,
    bad: HashSet<u64>,
    conflicts: HashSet<u64>,
    base: Vec<u64>,
    commits: HashMap<String, Vec<u64>>,
    /// The bases the queue has read, by commit: what each held (they are no commit the queue made).
    bases: HashMap<String, Vec<u64>>,
    tested: Vec<Vec<u64>>,
    ejected: Vec<(u64, String)>,
    base_moves_once: bool,
    /// Pull requests whose branch already contains the base they were opened on, by base content.
    up_to_date: HashMap<u64, Vec<u64>>,
    ci: Option<Verdict>,
    /// What CI says about one commit, before `ci` and the content are asked.
    ci_for: HashMap<String, Verdict>,
    read_only: bool,
    held: HashMap<u64, String>,
    /// Why a member may not land yet (what `[queue.land]` asks): the reason and whether it waits.
    merge_held: HashMap<u64, (String, bool)>,
    /// What the gate was asked about: the tested commit, or None for a landing without a test.
    merge_asked: Vec<Option<String>>,
    /// Members whose landing hold is a moment that has not come (`Merge-After`).
    merge_timed: HashSet<u64>,
    merge_unread: HashSet<u64>,
    /// Members whose own head cannot show a `[queue.land]` check: they are tested, not landed untested.
    skip_blocked: HashSet<u64>,
    shown: Vec<(u64, String, String)>,
    refuse_status_once: HashSet<u64>,
    status_attempts: Vec<u64>,
    frozen: Option<String>,
    /// What a person said about pausing, freezing and merge windows, and what the scopes may ask.
    rules: Rules,
    facts: BTreeMap<u64, Facts>,
    /// What GitHub says about the things a ready pull request depends on.
    deps: BTreeMap<u64, Vec<(Dep, Found)>>,
    /// What a description gained after the queue listed it: read only once GitHub is asked about the pull request
    /// itself (`fresh`), as the listing the descriptions are read from is corrected by that answer.
    deps_late: BTreeMap<u64, Vec<(Dep, Found)>>,
    /// Pull requests that got a new commit: their head is no longer `h<number>`.
    pushed: HashSet<u64>,
    /// How often a cancelled run may still be run again.
    retries_left: u32,
    retried: u32,
    called_off: Vec<String>,
    refuse_call_off: bool,
    going: bool,
    /// Pull requests that conflict only with one ahead of them in the batch, not the base.
    only_with_earlier: HashSet<u64>,
    probe_fails: bool,
    /// What GitHub answers when the base is moved (an error), and how often it was asked.
    ff_error: Option<String>,
    ff_calls: u32,
    /// The next fast-forward moves the base and then answers with an error: the answer got lost.
    ff_lost_answer: bool,
    /// What each ready pull request touches (`Hub::shape`); with none set, what `picture` says.
    shapes: BTreeMap<u64, Shape>,
    /// The checks that fail when a pull request is in a tested commit (default: one named `test`).
    check_names: HashMap<u64, Vec<String>>,
    /// The test branch each test was started on, in order.
    slots: Vec<usize>,
    /// The base each build started from (a commit it stacked on, or the base).
    built_on: Vec<String>,
    /// The names of the checks that failed on one commit, whatever it holds.
    fail_names_for: HashMap<String, Vec<String>>,
    /// The next `start_test` fails once, as GitHub may.
    fail_start: bool,
    /// Tips of batches that landed by being merged into a base that had moved.
    merged_into_base: Vec<String>,
    /// The merge commits `merge_commit` made, by the tip each merges.
    merge_commits: HashMap<String, String>,
    /// What `merge_commit` answers instead of making a commit.
    merge_error: Option<String>,
    /// The next `eject` fails once, as a write of GitHub's may.
    eject_fails: bool,
    /// A push from outside that lands on the base after the queue read it and before it moved it, once.
    push_before_move: bool,
    /// The helper branch that keeps the merge commit made last, until `release_merge`, and the members its message names.
    land_ref: Option<String>,
    land_members: Vec<u64>,
    /// `land_ref` cannot be read.
    land_ref_error: Option<String>,
    /// What GitHub answers to moving the base to a commit that is a merge the queue made (an error), where a commit
    /// that was tested moves it: a protection that wants checks on the commit.
    merge_ff_error: Option<String>,
    /// Merge commits the queue made that no check has run on (a commit that was built and tested has them).
    unchecked: HashSet<String>,
    /// How many times the helper branch was released.
    released: u32,
    /// `is_ancestor` fails with this, as a read of GitHub's may.
    compare_error: Option<String>,
    /// The next reads of the base fail this many times.
    base_read_fails: u32,
    /// The read of the base right after a fast-forward whose answer was lost fails as well.
    unreadable_after_lost_answer: bool,
    /// How many times each method of the hub was called (each is one request to GitHub, or one the
    /// cache answers with a 304): for the tests of what a pass costs.
    calls: BTreeMap<&'static str, u32>,
    /// What the priority rules look at, and the stacks (the ones that landed show as merged).
    layout: Layout,
    /// Pull requests pointed at another base branch, with the branch.
    retargeted: Vec<(u64, String)>,
    /// Pull requests whose new head holds the files of the old one (a rebase that changed nothing).
    rebased: HashSet<u64>,
    /// Pull requests whose next `eject` fails once, with what GitHub says.
    eject_err: BTreeMap<u64, String>,
    /// Pull requests whose `eject` fails every time (until removed), and how often each was asked.
    eject_down: BTreeMap<u64, String>,
    eject_asked: Vec<u64>,
    /// Pull requests whose `eject` takes the label off and then fails (the comment), once.
    eject_half: BTreeMap<u64, String>,
    /// Pull requests that are in the queue only because one above them is: they have no label to lose.
    propagated: HashSet<u64>,
    /// Pull requests that carry the label although the listing lacks them for now.
    still_labelled: HashSet<u64>,
    /// What GitHub answers when a pull request is pointed at another base: an error that passes
    /// (asked until it is cleared) or a refusal.
    retarget_err: Option<String>,
    retarget_refused: Option<String>,
    /// Pull requests that are merged, closed or pointed elsewhere by a person: `retarget` finds nothing to do.
    gone: HashSet<u64>,
    /// What the debt for stacks was and who had been taken out each time the state was kept (see `Hub::checkpoint`),
    /// and whether keeping it fails.
    checkpoints: Vec<(Vec<u64>, Vec<u64>)>,
    checkpoint_fails: bool,
    /// The layout is the one read before the batch landed: what landed still shows as open (as the
    /// reader's does until its next read).
    stale_layout: bool,
    /// How often GitHub was asked about the holds and the own checks of each pull request.
    holds_asked: Vec<u64>,
    checks_asked: Vec<u64>,
    /// What GitHub says of a pull request when `fresh` is asked, where it is not what the layout says
    /// (a person closed it, pointed it elsewhere, pushed to it or took its label off).
    fresh_over: BTreeMap<u64, Now>,
    /// What a person changed after the `fresh_late_after`-th ask: a change in the middle of a step.
    fresh_late: BTreeMap<u64, Now>,
    fresh_late_after: usize,
    /// The configured queue label, when it is not the default one (a reload of the configuration).
    label_name: Option<String>,
    /// What `rules` answers instead of the rules when it is set: the file could not be read.
    rules_err: Option<String>,
    /// What the rules and the clock say at the last look before an act (`rules_now`): a change a
    /// person made while the step was under way. None: nothing newer than the step's own reading.
    later: Option<Result<(Rules, u64), String>>,
    /// `later` is not seen by this many last looks, then it is.
    later_after: usize,
    later_asked: usize,
    /// How many pull requests were asked about in `holds` and in `checks`, in all.
    asked_holds: usize,
    asked_checks: usize,
    /// What the scopes say of the pull requests, how many pull requests the hub was asked the
    /// scopes of, and what was published for each batch.
    picture: crate::scopes::Picture,
    asked_scopes: usize,
    published: Vec<(String, crate::scopes::Meta)>,
    /// The tips that have a published note now, the batches the queue said had ended, the removals
    /// that are owed, those that were done, and whether the hub cannot do them.
    notes: Vec<String>,
    ended_tips: Vec<String>,
    owed: Vec<String>,
    settled: Vec<String>,
    settle_fails: bool,
    /// What pushing the test branch answers when it is set (an error), and how often it was asked.
    start_fails: Option<String>,
    start_calls: u32,
    /// The head commit of every question about a pull request's own checks.
    checked: Vec<String>,
    /// How often the hub was asked for the ready list.
    ready_calls: u32,
    /// Every `fresh` ask, by the numbers asked about; drafts GitHub shows now; whether it fails.
    fresh_calls: Vec<Vec<u64>>,
    drafts: HashSet<u64>,
    /// Pull requests GitHub has closed without merging (they may still carry the label), moved to
    /// another base, or does not have at all.
    closed: HashSet<u64>,
    moved_base: HashSet<u64>,
    missing: HashSet<u64>,
    /// Pull requests GitHub shows merged though the base's content does not hold them (a force push took the commit out).
    merged_shown: HashSet<u64>,
    /// Pull requests GitHub shows merged as a commit that is not the queue's (a person merged them).
    merged_by_other: HashSet<u64>,
    fresh_fails: bool,
    /// What the queue told the hub it had landed.
    landed: Vec<Vec<u64>>,
    /// The queue's label is `ünï` and GitHub spells it `ÜNÏ` on the pull requests.
    spelled: bool,
}

/// What a test says GitHub shows of a pull request now, where that is not what was read.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct Now {
    open: bool,
    merged: bool,
    base: String,
    head: String,
    updated: String,
    labels: Vec<String>,
}

impl Now {
    fn about(&self, number: u64) -> Labelled {
        let state = if self.merged { PrState::Merged } else if self.open { PrState::Open } else { PrState::Closed };
        Labelled { number, head: self.head.clone(), base: self.base.clone(), updated: self.updated.clone(), labels: self.labels.clone(), state, ..Labelled::default() }
    }
}

impl Fake {
    /// The calls made since the last time this was asked, and the total.
    fn take_calls(&mut self) -> (BTreeMap<&'static str, u32>, u32) {
        let c = std::mem::take(&mut self.calls);
        let n = c.values().sum();
        (c, n)
    }

    /// What a commit holds: one the queue built or merged, or a base it has read.
    fn commit(&self, sha: &str) -> Option<&Vec<u64>> {
        self.commits.get(sha).or_else(|| self.bases.get(sha))
    }
    fn at(&self, sha: &str) -> &Vec<u64> {
        self.commit(sha).unwrap_or_else(|| panic!("no commit {sha}"))
    }
    /// The queue label: the configured one, or the default.
    fn label_text(&self) -> String {
        self.label_name.clone().unwrap_or_else(|| "ready-to-merge".into())
    }
    fn new(ready: &[u64]) -> Fake {
        Fake { ready: ready.to_vec(), ..Fake::default() }
    }
    /// The removal of the notes that are owed, unless the hub cannot do it now.
    fn settle(&mut self) {
        if self.settle_fails {
            return;
        }
        for tip in std::mem::take(&mut self.owed) {
            self.notes.retain(|n| *n != tip);
            self.settled.push(tip);
        }
    }
    fn sha(prs: &[u64]) -> String {
        format!("c{prs:?}")
    }
}

impl Hub for Fake {
    fn shape(&mut self, prs: &[Pr]) -> Result<BTreeMap<u64, Shape>, String> {
        *self.calls.entry("shape").or_default() += 1;
        if self.shapes.is_empty() {
            return Ok(shape::of_picture(&self.picture));
        }
        Ok(prs.iter().filter_map(|p| self.shapes.get(&p.number).map(|s| (p.number, s.clone()))).collect())
    }
    fn is_ancestor(&mut self, ancestor: &str, descendant: &str) -> Result<bool, String> {
        *self.calls.entry("is_ancestor").or_default() += 1;
        if let Some(e) = &self.compare_error {
            return Err(e.clone());
        }
        let content = |sha: &str| if sha == Fake::sha(&self.base) { Some(self.base.clone()) } else { self.commit(sha).cloned() };
        Ok(match (content(ancestor), content(descendant)) {
            (Some(a), Some(d)) => a.iter().all(|n| d.contains(n)),
            _ => false,
        })
    }
    fn land_ref(&mut self) -> Result<Option<LandRef>, String> {
        *self.calls.entry("land_ref").or_default() += 1;
        if let Some(e) = &self.land_ref_error {
            return Err(e.clone());
        }
        Ok(self.land_ref.as_ref().map(|c| LandRef { commit: c.clone(), members: self.land_members.clone() }))
    }
    fn release_merge(&mut self) -> Result<(), String> {
        *self.calls.entry("release_merge").or_default() += 1;
        self.released += 1;
        self.land_ref = None;
        Ok(())
    }
    fn scopes(&mut self, prs: &[Pr]) -> Result<crate::scopes::Picture, String> {
        self.asked_scopes += prs.len();
        Ok(self.picture.clone())
    }
    fn publish(&mut self, tip: &str, meta: &crate::scopes::Meta) {
        self.published.push((tip.to_string(), meta.clone()));
        self.notes.push(tip.to_string());
    }
    fn ended(&mut self, tip: &str) {
        self.ended_tips.push(tip.to_string());
        if !self.owed.iter().any(|o| o == tip) {
            self.owed.push(tip.to_string());
        }
        self.settle();
    }
    fn owing(&self) -> Vec<String> {
        self.owed.clone()
    }
    fn owe(&mut self, tips: &[String]) {
        for t in tips {
            if !self.owed.contains(t) {
                self.owed.push(t.clone());
            }
        }
        self.settle();
    }
    fn ready(&mut self) -> Result<Vec<Pr>, String> {
        *self.calls.entry("ready").or_default() += 1;
        self.ready_calls += 1;
        Ok(self.ready.iter().filter(|n| !self.base.contains(n) && !self.closed.contains(n) && !self.moved_base.contains(n)).map(|n| Pr { number: *n, head_sha: if self.pushed.contains(n) { format!("n{n}") } else { format!("h{n}") } }).collect())
    }
    fn base_branch(&self) -> String {
        "main".into()
    }
    fn queue_label(&self) -> String {
        if self.spelled { "\u{fc}n\u{ef}".into() } else { self.label_text() }
    }
    /// GitHub now: what the fake holds at this moment, whatever an earlier `ready` said. Every number
    /// that exists, with its label, base and state as they are; a member of a stack as the layout says
    /// it is (what was read of it), unless a test says a person changed it (`fresh_over`, `fresh_late`).
    fn fresh(&mut self, numbers: &[u64]) -> Result<Vec<Labelled>, String> {
        self.fresh_calls.push(numbers.to_vec());
        if self.fresh_fails {
            return Err("GitHub did not answer".into());
        }
        for n in numbers {
            if let Some(d) = self.deps_late.remove(n) {
                self.deps.insert(*n, d);
            }
        }
        let l = self.layout(&[])?;
        let state = |n: &u64| if self.base.contains(n) || self.merged_shown.contains(n) { PrState::Merged } else if self.closed.contains(n) { PrState::Closed } else { PrState::Open };
        let mut out = Vec::new();
        for n in numbers.iter().filter(|n| !self.missing.contains(n)) {
            if let Some(f) = self.fresh_late.get(n).filter(|_| self.fresh_calls.len() > self.fresh_late_after) {
                out.push(f.about(*n));
            } else if let Some(f) = self.fresh_over.get(n) {
                out.push(f.about(*n));
            } else if let Some(m) = l.stacks.members.get(n) {
                let standing = m.standing;
                let labels = if l.own.contains(n) { vec![if self.spelled { "\u{dc}N\u{cf}".into() } else { self.label_text() }] } else { Vec::new() };
                out.push(Labelled { number: *n, head: m.head_sha.clone(), base: m.base_ref.clone(), labels, draft: standing == crate::stacks::Standing::Draft, state: match standing { crate::stacks::Standing::Merged => PrState::Merged, crate::stacks::Standing::Open | crate::stacks::Standing::Draft => PrState::Open, _ => PrState::Closed }, ..Labelled::default() });
            } else {
                out.push(Labelled {
                    number: *n,
                    head: if self.pushed.contains(n) { format!("n{n}") } else { format!("h{n}") },
                    draft: self.drafts.contains(n),
                    base: if self.moved_base.contains(n) { "release".into() } else { "main".into() },
                    labels: if self.ready.contains(n) { vec!["bug".into(), if self.spelled { "\u{dc}N\u{cf}".into() } else { "ready-to-merge".into() }] } else { vec!["bug".into()] },
                    state: state(n),
                    merge_commit: if self.merged_by_other.contains(n) { "someone-elses".into() } else { String::new() },
                    ..Labelled::default()
                });
            }
        }
        Ok(out)
    }
    fn landed(&mut self, members: &[Pr], _tip: &str) {
        self.landed.push(members.iter().map(|p| p.number).collect());
    }
    fn checks(&mut self, sha: &str) -> Result<Verdict, String> {
        *self.calls.entry("checks").or_default() += 1;
        self.asked_checks += 1;
        self.checked.push(sha.to_string());
        let n: u64 = sha[1..].parse().unwrap();
        self.checks_asked.push(n);
        Ok(*self.own_checks.get(&n).unwrap_or(&Verdict::Green))
    }
    fn going(&mut self, _sha: &str) -> Result<bool, String> {
        *self.calls.entry("going").or_default() += 1;
        Ok(self.going)
    }
    fn runs(&mut self, sha: &str) -> Result<Verdict, String> {
        *self.calls.entry("runs").or_default() += 1;
        if self.fail_runs {
            return Err("GitHub cannot be read".into());
        }
        if let Some(v) = self.ci_for.get(sha) {
            return Ok(*v);
        }
        if let Some(v) = self.ci {
            return Ok(v);
        }
        let content = &self.at(sha);
        Ok(if content.iter().any(|n| self.bad.contains(n)) { Verdict::Red } else { Verdict::Green })
    }
    fn stopped(&self) -> Option<String> {
        self.stopped.clone()
    }
    fn base_sha(&mut self) -> Result<String, String> {
        *self.calls.entry("base_sha").or_default() += 1;
        if self.base_read_fails > 0 {
            self.base_read_fails -= 1;
            return Err("GitHub did not answer".into());
        }
        let sha = Fake::sha(&self.base);
        self.bases.entry(sha.clone()).or_insert_with(|| self.base.clone());
        Ok(sha)
    }
    fn tree(&mut self, sha: &str) -> Result<String, String> {
        *self.calls.entry("tree").or_default() += 1;
        // A head that contains base content B holds B plus itself; anything else is unique.
        if let Some(n) = sha.strip_prefix('h').and_then(|n| n.parse::<u64>().ok()) {
            return Ok(match self.up_to_date.get(&n) {
                Some(base) => {
                    let mut c = base.clone();
                    c.push(n);
                    format!("t{c:?}")
                }
                None => format!("t-head-{n}"),
            });
        }
        if let Some(n) = sha.strip_prefix('n') {
            let same = n.parse::<u64>().is_ok_and(|k| self.rebased.contains(&k));
            return Ok(if same { format!("t-head-{n}") } else { format!("t-new-head-{n}") });
        }
        Ok(format!("t{:?}", self.at(sha)))
    }
    fn build(&mut self, base: &str, prs: &[Pr]) -> Result<(String, Vec<u64>), String> {
        *self.calls.entry("build").or_default() += 1;
        if self.read_only {
            return Err("read-only".into());
        }
        self.built_on.push(base.to_string());
        let ok: Vec<u64> = prs.iter().map(|p| p.number).filter(|n| !self.conflicts.contains(n)).collect();
        // On a commit the queue built before, the batch holds what that one holds; else on the base.
        let mut content = self.commit(base).cloned().unwrap_or_else(|| self.base.clone());
        content.extend(&ok);
        let sha = Fake::sha(&content);
        self.commits.insert(sha.clone(), content);
        self.unchecked.remove(&sha);
        Ok((sha, ok))
    }
    fn start_test(&mut self, sha: &str, slot: usize) -> Result<(), String> {
        *self.calls.entry("start_test").or_default() += 1;
        if std::mem::take(&mut self.fail_start) {
            return Err("GitHub said no".into());
        }
        self.slots.push(slot);
        self.start_calls += 1;
        if let Some(e) = &self.start_fails {
            return Err(e.clone());
        }
        let content = self.at(sha).clone();
        self.tested.push(content.into_iter().filter(|n| !self.base.contains(n)).collect());
        Ok(())
    }
    fn failures(&mut self, sha: &str) -> Result<Vec<String>, String> {
        *self.calls.entry("failures").or_default() += 1;
        if let Some(v) = self.fail_names_for.get(sha) {
            return Ok(v.clone());
        }
        let mut names: Vec<String> = self.at(sha).iter().filter(|n| self.bad.contains(n)).flat_map(|n| self.check_names.get(n).cloned().unwrap_or_else(|| vec!["test".to_string()])).collect();
        names.sort();
        names.dedup();
        Ok(names)
    }
    fn merge_commit(&mut self, base_sha: &str, tip: &str, members: &[u64]) -> Result<Option<String>, String> {
        *self.calls.entry("merge_commit").or_default() += 1;
        if let Some(e) = &self.merge_error {
            return Err(e.clone());
        }
        let mut content = self.commit(base_sha).cloned().ok_or("unknown base")?;
        let theirs = self.at(tip).clone();
        if theirs.iter().all(|n| content.contains(n)) {
            return Ok(Some(base_sha.to_string()));
        }
        for n in theirs {
            if !content.contains(&n) {
                content.push(n);
            }
        }
        let sha = Fake::sha(&content);
        self.commits.insert(sha.clone(), content);
        self.merge_commits.insert(sha.clone(), tip.to_string());
        self.unchecked.insert(sha.clone());
        self.land_ref = Some(sha.clone());
        self.land_members = members.to_vec();
        Ok(Some(sha))
    }
    fn conflicts_with_base(&mut self, _base: &str, pr: &Pr) -> Result<bool, String> {
        *self.calls.entry("conflicts_with_base").or_default() += 1;
        if self.probe_fails {
            return Err("probe failed".into());
        }
        Ok(!self.only_with_earlier.contains(&pr.number))
    }
    fn fast_forward(&mut self, sha: &str, _: MoveToken) -> Result<bool, String> {
        *self.calls.entry("fast_forward").or_default() += 1;
        self.ff_calls += 1;
        if let Some(e) = &self.ff_error {
            return Err(e.clone());
        }
        if let (Some(e), true) = (&self.merge_ff_error, self.unchecked.contains(sha)) {
            return Err(e.clone());
        }
        if std::mem::take(&mut self.base_moves_once) {
            self.base.push(900);
            return Ok(false);
        }
        if std::mem::take(&mut self.push_before_move) {
            self.base.push(901);
        }
        // A commit built on a base that is not this one any more is not a fast-forward of it.
        if !self.base.iter().all(|n| self.at(sha).contains(n)) {
            return Ok(false);
        }
        self.base = self.at(sha).clone();
        if let Some(tip) = self.merge_commits.get(sha) {
            self.merged_into_base.push(tip.clone());
        }
        if std::mem::take(&mut self.ff_lost_answer) {
            if std::mem::take(&mut self.unreadable_after_lost_answer) {
                self.base_read_fails = 1;
            }
            return Err("connection reset".into());
        }
        Ok(true)
    }
    fn eject(&mut self, pr: u64, why: &str) -> Result<(), String> {
        *self.calls.entry("eject").or_default() += 1;
        if std::mem::take(&mut self.eject_fails) {
            return Err("GitHub said no".into());
        }
        self.eject_asked.push(pr);
        if let Some(e) = self.eject_down.get(&pr) {
            return Err(e.clone());
        }
        if let Some(e) = self.eject_err.remove(&pr) {
            return Err(e);
        }
        let labelled: Vec<u64> = self.ready.iter().copied().filter(|n| !self.propagated.contains(n)).collect();
        if !self.propagated.contains(&pr) {
            self.ready.retain(|n| *n != pr);
        }
        // A member that stands in the queue for the ones above leaves with the last of them.
        if labelled.iter().all(|n| *n == pr) {
            self.ready.retain(|n| !self.propagated.contains(n));
        }
        if let Some(e) = self.eject_half.remove(&pr) {
            return Err(e);
        }
        self.ejected.push((pr, why.to_string()));
        Ok(())
    }
    fn carries_label(&mut self, pr: u64) -> Result<bool, String> {
        Ok(self.still_labelled.contains(&pr) || (self.ready.contains(&pr) && !self.propagated.contains(&pr)))
    }
    fn holds(&mut self, prs: &[Pr]) -> Result<Vec<(u64, String)>, String> {
        *self.calls.entry("holds").or_default() += 1;
        self.asked_holds += prs.len();
        self.holds_asked.extend(prs.iter().map(|p| p.number));
        Ok(prs.iter().filter_map(|p| self.held.get(&p.number).map(|w| (p.number, w.clone()))).collect())
    }
    fn skip_test_hold(&mut self, p: &Pr) -> Result<Option<String>, String> {
        Ok(self.skip_blocked.contains(&p.number).then(|| "this check is reported only on tested commits and this landing has none".to_string()))
    }
    fn merge_holds(&mut self, prs: &[Pr], tested: Option<&str>) -> Result<Vec<Hold>, String> {
        self.merge_asked.push(tested.map(str::to_string));
        Ok(prs.iter().filter_map(|p| self.merge_held.get(&p.number).map(|(w, waiting)| Hold { number: p.number, why: w.clone(), waiting: *waiting, timed: self.merge_timed.contains(&p.number), unread: self.merge_unread.contains(&p.number) })).collect())
    }
    fn depends(&mut self, _prs: &[Pr]) -> Result<BTreeMap<u64, Vec<(Dep, Found)>>, String> {
        *self.calls.entry("depends").or_default() += 1;
        Ok(self.deps.clone())
    }
    fn frozen(&mut self) -> Result<Option<String>, String> {
        *self.calls.entry("frozen").or_default() += 1;
        Ok(self.frozen.clone())
    }
    fn rules(&mut self) -> Result<Rules, String> {
        if let Some(e) = &self.rules_err {
            return Err(e.clone());
        }
        Ok(self.rules.clone())
    }
    fn rules_now(&mut self) -> Result<Option<(Rules, u64)>, String> {
        self.later_asked += 1;
        if self.later_asked <= self.later_after {
            return Ok(None);
        }
        self.later.clone().transpose()
    }
    fn writes(&self) -> bool {
        !self.read_only
    }
    fn facts(&mut self, prs: &[Pr]) -> Result<BTreeMap<u64, Facts>, String> {
        Ok(prs.iter().filter(|p| !self.missing.contains(&p.number)).map(|p| {
            let n = p.number;
            (n, self.facts.get(&n).cloned().unwrap_or_else(|| Facts { number: n, base: self.base_branch(), author: format!("author{n}"), ..Facts::default() }))
        }).collect())
    }
    fn layout(&mut self, _prs: &[Pr]) -> Result<Layout, String> {
        let mut l = self.layout.clone();
        l.own = self.ready.iter().copied().filter(|n| !self.propagated.contains(n) && !self.base.contains(n)).collect();
        for m in l.stacks.members.values_mut().filter(|m| !self.stale_layout && self.base.contains(&m.number)) {
            m.standing = crate::stacks::Standing::Merged;
        }
        Ok(l)
    }
    fn checkpoint(&mut self, state: &State) -> Result<(), String> {
        if self.checkpoint_fails {
            return Err("disk full".into());
        }
        self.checkpoints.push((state.cascade.iter().map(|o| o.gone).collect(), self.ejected.iter().map(|(n, _)| *n).collect()));
        Ok(())
    }
    fn retarget(&mut self, pr: u64, mv: &Move) -> Result<Retarget, String> {
        if self.gone.contains(&pr) {
            return Ok(Retarget::Gone);
        }
        if let Some(e) = &self.retarget_err {
            return Err(e.clone());
        }
        if let Some(why) = &self.retarget_refused {
            return Ok(Retarget::Refused(why.clone()));
        }
        self.retargeted.push((pr, mv.to.clone()));
        Ok(Retarget::Done)
    }
    fn show(&mut self, pr: u64, state: &str, text: &str) {
        self.show_ok(pr, state, text);
    }
    fn show_ok(&mut self, pr: u64, state: &str, text: &str) -> Wrote {
        self.status_attempts.push(pr);
        if self.refuse_status_once.remove(&pr) {
            return Wrote::Refused { status: 422, why: "head unavailable".into() };
        }
        self.shown.push((pr, state.to_string(), text.to_string()));
        Wrote::Done
    }
    fn retry(&mut self, _sha: &str) -> Result<bool, String> {
        *self.calls.entry("retry").or_default() += 1;
        if self.retries_left == 0 {
            return Ok(false);
        }
        self.retries_left -= 1;
        self.retried += 1;
        Ok(true)
    }
    fn call_off(&mut self, sha: &str) -> Result<(), String> {
        *self.calls.entry("call_off").or_default() += 1;
        if self.read_only {
            return Err("dry run: would cancel the runs".into());
        }
        if self.refuse_call_off {
            return Err("call_off refused".into());
        }
        self.called_off.push(sha.to_string());
        Ok(())
    }
}

const LIM: Limits = Limits { batch_max: 4, timeout_secs: 3600, no_ci_secs: 600, skip_identical: true, reuse_red: true, retries: 0, backoff: Backoff::TODAY, reset_on_external_merge: true, told: 25, rules: Vec::new(), max_interruptions: 2, plan: Plan::TODAY };

/// What the loop does for one pass: read the ready list once, then step on it. The tests keep
/// changing what the fake repository holds between steps, so each step reads it afresh.
fn step(state: &mut State, hub: &mut dyn Hub, lim: &Limits, now: u64) -> Result<Did, String> {
    state.begin_pass();
    let queued = super::read_ready(state, hub)?;
    super::step(state, hub, lim, now, &queued)
}

/// The same on a list the test gives.
fn step_on(state: &mut State, hub: &mut dyn Hub, lim: &Limits, now: u64, queued: &[Pr]) -> Result<Did, String> {
    state.begin_pass();
    super::step(state, hub, lim, now, queued)
}

/// The two halves a step cut a failed batch into, without the words of the failure.
fn cut_of(d: Did) -> Option<(Vec<u64>, Vec<u64>)> {
    if let Did::Split(a, z, _) = d { Some((a, z)) } else { None }
}

fn drain(state: &mut State, hub: &mut Fake) -> Vec<Did> {
    drain_with(state, hub, &LIM)
}

/// Steps until nothing is left to do.
fn run(state: &mut State, hub: &mut Fake, lim: &Limits) -> Vec<Did> {
    drain_with(state, hub, lim)
}

fn drain_with(state: &mut State, hub: &mut Fake, lim: &Limits) -> Vec<Did> {
    let mut log = Vec::new();
    for t in 0..100 {
        let d = step(state, hub, lim, t).unwrap();
        if matches!(d, Did::Idle | Did::Held(_) | Did::Frozen(_)) {
            return log;
        }
        log.push(d);
    }
    panic!("queue did not settle: {log:?}");
}

fn dep(n: u64) -> Dep {
    Dep { repo: None, number: n }
}

mod batches;
mod changed;
mod combined;
mod compose;
mod cost;
mod cost_pick;
mod doubt;
mod freeze;
mod fresh;
mod gate;
mod guard;
mod guarantees;
mod land;
mod method;
mod model;
mod owe;
mod order;
mod pushes;
mod reach;
mod refusal;
mod scopes;
mod speculative;
mod split;
mod splitting;
mod stack;
mod stops;
mod stuck;
mod stale;
mod verdict;
