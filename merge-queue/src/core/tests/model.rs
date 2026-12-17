//! A randomised model of the queue against a hub that knows the truth: which commits are bad (alone,
//! or together with another pull request), which CI runs are flaky or cancelled, what GitHub has done
//! to the base. Each seed draws a configuration (mode, split strategy, number of checks, retries, ...)
//! and a story (new commits, unlabels, closes, pushes from outside, write failures before or after the
//! write applied, restarts, a step whose state is lost), and runs the queue to the end. It checks:
//! G1 nothing bad in truth is ever on the base, and only what was asked to land lands; G2 no pull
//! request that is good in truth against what landed before it is ejected; G3 the queue ends with no
//! pull request lost or stuck; G4 no pull request or slot in two places; G1-told every pull request that
//! landed by a merge into a base that had moved was told so. An outside push that arrives between the
//! queue's read of the base and its landing is part of the story (`RACE` in the scripted one, and 3 in 100
//! of the landings by merge in a random one). Knobs that make the world harder, each over its own range of seeds:
//! `MQ_WIPE` (a restart loses the whole state), `MQ_LIE` (a bad pair between pull requests that share no
//! scope: the base then holds a combination the scopes promised was safe; no good pull request may be
//! taken out for it, and a queue that holds its base red must have told everything waiting), `MQ_CAP=1`
//! (one check at a time), `MQ_INDEP` (the modes where batches do not wait for each other, always),
//! `MQ_LOSTFF` (half of the landings by merge apply the move, lose the answer, fail the reads after it and
//! mostly have a push land on top: the merge is in the base's history and must still be a landing: told,
//! counted), `MQ_REDBASE` (a pull request that mends a bad pair is likely, and pairs are forced: a base
//! known red goes on being tested one batch at a time, a green batch lands, a red one blames nobody, and
//! time goes on to the re-test of the bare base), `MQ_NOMEND` (none mends), `MQ_PAUSE` and `MQ_FREEZE` (for a window of
//! steps: under a pause nothing is built, tested or moved, under a freeze nothing lands and testing goes on: G5),
//! `MQ_NOJOIN` (a merge method that makes no merge commit: a moved base has the batch built again), `MQ_LINES=n`.
//!
//! The sets of knobs that are run, by name, are in `tools/model-sweep.sh` (`tools/model-sweep.sh LO HI [SET...]`,
//! no set is every set): `default`, `cap` (`MQ_CAP`), `indep` (`MQ_INDEP`), `wipe` (`MQ_WIPE`), `redbase`
//! (`MQ_REDBASE`), `pause` (`MQ_PAUSE`), `freeze` (`MQ_FREEZE`), `nojoin-indep` (`MQ_NOJOIN MQ_INDEP`), `indep-lie-wipe`,
//! `lostff-indep`, `redbase-lie-indep`, `pause-freeze-lostff-indep`, `all` (`MQ_REDBASE MQ_WIPE MQ_INDEP MQ_LOSTFF
//! MQ_LIE`) and `everything` (those five, and `MQ_PAUSE MQ_FREEZE MQ_NOJOIN`). The sets with `MQ_LIE` or `MQ_LOSTFF`
//! are run over 0..1500000 seeds, the others over 0..200000 (`tools/model-sweep.sh --list`). The model only runs configurations `config validate` accepts: the modes where batches do not
//! wait for each other always have scopes declared.
//! A run ends when the queue has idled for 3 steps and nothing is ready, or for 100 steps (the queue waits for time too: a
//! refusal's back-off, the re-test of a base; 3 idle steps with a pull request waiting is no proof that nothing will happen).
//!
//! What the oracle does not hold the queue to, each a design decision (the reason is the setting's or the world's,
//! not a case the queue failed): (1) an ejection by the settings' own limit on bisection (`dropped by bisection`,
//! `splitting it again would use more`): the queue was told to stop looking after so many attempts, and says so;
//! (2) a base the queue holds red while the content is good in truth is not G2 when runs are flaky: a flaky red
//! is a verdict once the retries are used, as it is for a batch, and the bare base is tested again later; (3) under
//! `MQ_LIE` a base that became bad in truth by a landing by merge is counted (`LIE_COMBINED_BAD_BASE`), not failed:
//! the scopes promised that the two share nothing, which is the configuration's claim, and G1-told holds the queue
//! to telling every such landing; (4) a pull request tried on a red base is not asked to be landed or ejected at the
//! end (G3): it waits for the base or for its own change, and has been told so (`tried`), which G3 checks.
//!
//! `the_model_holds_over_a_fixed_set_of_seeds` runs in `cargo test`; the same over a range from the
//! environment (`MQ_LO`, `MQ_HI`, `MQ_SHOW` failing seeds to print) is `--ignored`. A failing seed is
//! printed with its trace and can be run alone with `MQ_LO=<seed> MQ_HI=<seed+1>`.
use super::*;
use queue_settings::{Mode, Split};
use std::collections::{HashMap, HashSet};

thread_local! {
    /// Set by a scripted story: an outside push reaches the base between the queue's read of it and its landing.
    static RACE: std::cell::Cell<bool> = std::cell::Cell::new(false);
    /// The pull requests that landed in a combined landing, and those told they did (G1-told).
    static COMBINED_PRS: std::cell::RefCell<BTreeSet<u64>> = std::cell::RefCell::new(BTreeSet::new());
    static TOLD_PRS: std::cell::RefCell<BTreeSet<u64>> = std::cell::RefCell::new(BTreeSet::new());
    /// The pull requests told that the base branch is red.
    static RED_TOLD: std::cell::RefCell<BTreeSet<u64>> = std::cell::RefCell::new(BTreeSet::new());
}
thread_local! { static COV: std::cell::RefCell<BTreeMap<String,u64>> = std::cell::RefCell::new(BTreeMap::new()); }

#[derive(Clone, Debug)]
struct P {
    ver: u64,
    labeled: bool,
    closed: bool,
    conflict: bool,
    own_red: bool,
    own_at: u64,
    utd: Option<Vec<u64>>,
    scopes: Vec<String>,
    barrier: bool,
    /// What it puts on a base makes the combinations that were bad good again: a fix on top of a red base.
    mends: bool,
}

#[derive(Clone, Debug)]
enum Kind {
    Green,
    Red,
    Flaky,
    Cancelled,
}
#[derive(Clone, Debug)]
struct Att {
    kind: Kind,
    pick_at: u64,
    red_at: u64,
    done_at: u64,
}

struct M {
    rng: Rng,
    now: u64,
    prs: BTreeMap<u64, P>,
    hist: HashMap<u64, (bool, u8)>,
    pairs: BTreeMap<(u64, u64), u8>,
    commits: HashMap<String, (Vec<u64>, Option<String>)>,
    base: String,
    nc: u64,
    tests: HashMap<String, Vec<Att>>,
    retries_used: HashMap<String, u32>,
    budget: HashMap<String, u32>,
    started_trees: HashSet<String>,
    green_head_trees: HashSet<String>,
    ejected: Vec<(u64, String, u64, bool)>,
    viol: Vec<String>,
    fail_in: Option<(u32, bool)>,
    fail_after: bool,
    with_shapes: bool,
    retries_cfg: u32,
    serial: bool,
    combined: u32,
    writes: u64,
    flaky: bool,
    slow: Option<u64>,
    /// The next reads of the base fail this many times, and the next compares of two commits (`Hub::is_ancestor`).
    base_reads_fail: u32,
    compares_fail: u32,
    /// The commit the helper branch of a merge keeps, with the members its message names (`Hub::release_merge`
    /// lets go of it).
    land_ref: Option<(String, Vec<u64>)>,
    /// How many fast-forwards applied and then lost their answer, with a push on top, and how many times a compare failed.
    lost_ff: u32,
    /// What a person has stopped just now (`MQ_PAUSE`, `MQ_FREEZE`): the reason of a pause, and of a freeze in force. A
    /// pause means nothing is built, tested or landed; a freeze that nothing lands, and testing goes on.
    paused: Option<String>,
    frozen: Option<String>,
}

/// The reason of a pause or a freeze whose window holds step `t`.
fn stopped(window: &Option<(u64, u64)>, t: u64, what: &str) -> Option<String> {
    window.filter(|(a, b)| (*a..*b).contains(&t)).map(|_| format!("the model's {what}"))
}

fn item(n: u64, v: u64) -> u64 {
    n * 1000 + v
}
/// Pull requests are items below 100 million (`item`), what comes from outside is above.
fn is_pr(i: u64) -> bool {
    i < 100_000_000
}

impl M {
    fn bad(&self, c: &[u64]) -> bool {
        if c.iter().any(|i| self.hist.get(i).is_some_and(|h| h.0)) {
            return true;
        }
        let has = |n: u64| c.iter().any(|i| is_pr(*i) && i / 1000 == n);
        // What a pull request that mends puts on the base makes what was bad together good again.
        if c.iter().any(|i| is_pr(*i) && self.prs.get(&(i / 1000)).is_some_and(|p| p.mends)) {
            return false;
        }
        // The push of the story that sets `RACE` is bad together with PR1.
        if c.contains(&900_500_000) && has(1) {
            return true;
        }
        self.pairs.keys().any(|(a, b)| has(*a) && has(*b))
    }
    fn names(&self, c: &[u64]) -> Vec<String> {
        let mut v: Vec<String> = c.iter().filter_map(|i| self.hist.get(i).filter(|h| h.0).map(|h| format!("c{}", h.1))).collect();
        let has = |n: u64| c.iter().any(|i| is_pr(*i) && i / 1000 == n);
        for ((a, b), k) in &self.pairs {
            if has(*a) && has(*b) {
                v.push(format!("c{k}"));
            }
        }
        v.sort();
        v.dedup();
        v
    }
    fn tree_of(c: &[u64]) -> String {
        let mut s = c.to_vec();
        s.sort_unstable();
        s.dedup();
        format!("t{s:?}")
    }
    fn base_content(&self) -> Vec<u64> {
        self.commits[&self.base].0.clone()
    }
    fn has_landed(&self, n: u64) -> bool {
        self.base_content().iter().any(|i| is_pr(*i) && i / 1000 == n)
    }
    fn ancestor(&self, a: &str, b: &str) -> bool {
        let mut cur = Some(b.to_string());
        while let Some(c) = cur {
            if c == a {
                return true;
            }
            cur = self.commits.get(&c).and_then(|x| x.1.clone());
        }
        false
    }
    fn head_of(sha: &str) -> Option<(u64, u64)> {
        let r = sha.strip_prefix('h')?;
        let (n, v) = r.split_once('v')?;
        Some((n.parse().ok()?, v.parse().ok()?))
    }
    fn gate(&mut self) -> Result<(), String> {
        self.writes += 1;
        if let Some((k, after)) = self.fail_in {
            if k == 0 {
                self.fail_in = None;
                if after {
                    self.fail_after = true;
                } else {
                    return Err("injected: GitHub refused".into());
                }
            } else {
                self.fail_in = Some((k - 1, after));
            }
        }
        Ok(())
    }
    fn after<T>(&mut self, r: Result<T, String>) -> Result<T, String> {
        if std::mem::take(&mut self.fail_after) {
            return Err("injected: write applied, answer lost".into());
        }
        r
    }
    fn new_attempt(&mut self, sha: &str, first: bool) -> Att {
        let content = self.commits[sha].0.clone();
        let truth_bad = self.bad(&content);
        if first {
            let b = if !self.flaky { 0 } else if self.retries_cfg > 0 { self.rng.below(self.retries_cfg as u64 + 1) as u32 } else { self.rng.below(3) as u32 };
            self.budget.insert(sha.to_string(), b);
        }
        let now = self.now;
        let pick_at = now + self.rng.below(2);
        let rd = pick_at + 1 + self.rng.below(6);
        if truth_bad {
            let done = rd + self.rng.below(5);
            return Att { kind: Kind::Red, pick_at, red_at: rd, done_at: done };
        }
        let left = self.budget.get(sha).copied().unwrap_or(0);
        if left > 0 {
            self.budget.insert(sha.to_string(), left - 1);
            let kind = if self.retries_cfg > 0 && self.rng.pct(60) { Kind::Flaky } else { Kind::Cancelled };
            let done = rd + self.rng.below(4);
            return Att { kind, pick_at, red_at: rd, done_at: done };
        }
        let mut done = pick_at + 1 + self.rng.below(8);
        if let Some(sl) = self.slow {
            // The slow pull request is slow until it is on the base (a landed one is no longer tested alone).
            if content.iter().any(|i| is_pr(*i) && i / 1000 == sl) && !self.base_content().iter().any(|i| is_pr(*i) && i / 1000 == sl) {
                done += std::env::var("MQ_SLOWADD").ok().and_then(|v| v.parse().ok()).unwrap_or(15);
            }
        }
        Att { kind: Kind::Green, pick_at, red_at: done, done_at: done }
    }
    /// A push from outside, bad together with PR1 (see `bad`).
    /// A push from outside that is bad together with PR1, which the queue may be landing right now: the
    /// queue must not put PR1 on it unseen. Where PR1 is on the base already (or the push is) the outsider is
    /// the one who broke it, and the push is an ordinary one.
    fn outside_push_bad_with_pr1(&mut self) {
        let mut c = self.base_content();
        self.nc += 1;
        let pr1_there = c.iter().any(|i| is_pr(*i) && i / 1000 == 1);
        c.push(if pr1_there || c.contains(&900_500_000) { 900_600_000 + self.nc as u64 } else { 900_500_000 });
        let o = format!("o{}", self.nc);
        self.commits.insert(o.clone(), (c, Some(self.base.clone())));
        self.base = o;
    }
    fn check_landing(&mut self, sha: &str, combined: bool) {
        let content = self.commits[sha].0.clone();
        let prev = self.commits[&self.base].0.clone();
        if self.bad(&content) && combined && env("MQ_LIE") {
            // The scopes lie: pull requests that share none were bad together, and the queue merged them
            // as it was told it could. The outcome is the configuration's; it must be told (G1-told).
            COV.with(|c| *c.borrow_mut().entry("LIE_COMBINED_BAD_BASE".into()).or_insert(0u64) += 1);
        } else if self.bad(&content) {
            self.viol.push(format!("G1: base became content that is bad in truth: {content:?} (combined={combined})"));
        }
        if combined {
            COMBINED_PRS.with(|c| c.borrow_mut().extend(content.iter().filter(|i| is_pr(**i) && !prev.contains(i)).map(|i| i / 1000)));
        }
        for i in content.iter().filter(|i| is_pr(**i) && !prev.contains(i)) {
            let n = i / 1000;
            match self.prs.get(&n) {
                Some(p) if p.ver == i % 1000 && p.labeled && !p.closed => {}
                other => self.viol.push(format!("G1b: landed PR {n} version {} but PR is {other:?}", i % 1000)),
            }
        }
        if !combined {
            let tr = M::tree_of(&content);
            if !self.started_trees.contains(&tr) && !self.green_head_trees.contains(&tr) {
                self.viol.push(format!("G1c: fast_forward to a tree CI was never asked about: {content:?}"));
            }
        }
    }
}

impl Hub for M {
    fn base_branch(&self) -> String {
        "main".into()
    }
    fn queue_label(&self) -> String {
        "ready-to-merge".into()
    }
    fn frozen(&mut self) -> Result<Option<String>, String> {
        Ok(self.frozen.clone())
    }
    fn rules(&mut self) -> Result<Rules, String> {
        Ok(Rules { pause: self.paused.clone().map(|reason| crate::core::rules::PauseRec { repo: None, base: None, reason, since: 0 }), ..Rules::default() })
    }
    fn rules_now(&mut self) -> Result<Option<(Rules, u64)>, String> {
        Ok(Some((Hub::rules(self)?, self.now)))
    }
    /// GitHub now, which in the model is the same as the listing: every number that exists with its label, state and head.
    fn fresh(&mut self, numbers: &[u64]) -> Result<Vec<Labelled>, String> {
        let base = self.base_content();
        Ok(numbers
            .iter()
            .filter_map(|n| self.prs.get(n).map(|p| (n, p)))
            .map(|(n, p)| {
                let state = if base.iter().any(|i| is_pr(*i) && i / 1000 == *n) { PrState::Merged } else if p.closed { PrState::Closed } else { PrState::Open };
                Labelled { number: *n, head: format!("h{n}v{}", p.ver), base: "main".into(), labels: if p.labeled { vec!["ready-to-merge".into()] } else { Vec::new() }, state, ..Labelled::default() }
            })
            .collect())
    }
    fn ready(&mut self) -> Result<Vec<Pr>, String> {
        let base = self.base_content();
        Ok(self
            .prs
            .iter()
            .filter(|(n, p)| p.labeled && !p.closed && !base.iter().any(|i| is_pr(*i) && i / 1000 == **n))
            .map(|(n, p)| Pr { number: *n, head_sha: format!("h{n}v{}", p.ver) })
            .collect())
    }
    fn checks(&mut self, sha: &str) -> Result<Verdict, String> {
        let (n, v) = M::head_of(sha).ok_or("bad head")?;
        let p = &self.prs[&n];
        if p.ver != v || p.own_red {
            return Ok(Verdict::Red);
        }
        if self.now < p.own_at {
            return Ok(Verdict::Pending);
        }
        if let Some(u) = &p.utd {
            let mut c = u.clone();
            c.push(item(n, v));
            self.green_head_trees.insert(M::tree_of(&c));
        }
        Ok(Verdict::Green)
    }
    fn runs(&mut self, sha: &str) -> Result<Verdict, String> {
        let Some(a) = self.tests.get(sha).and_then(|v| v.last()).cloned() else { return Ok(Verdict::Nothing) };
        let now = self.now;
        if now < a.pick_at {
            return Ok(Verdict::Nothing);
        }
        Ok(match a.kind {
            Kind::Green => {
                if now >= a.done_at {
                    let t = M::tree_of(&self.commits[sha].0);
                    self.green_head_trees.insert(t);
                    Verdict::Green
                } else {
                    Verdict::Pending
                }
            }
            Kind::Red | Kind::Flaky => {
                if now >= a.red_at { Verdict::Red } else { Verdict::Pending }
            }
            Kind::Cancelled => {
                if now >= a.done_at { Verdict::Interrupted } else { Verdict::Pending }
            }
        })
    }
    fn going(&mut self, sha: &str) -> Result<bool, String> {
        Ok(self.tests.get(sha).and_then(|v| v.last()).is_some_and(|a| self.now < a.done_at))
    }
    fn base_sha(&mut self) -> Result<String, String> {
        if self.base_reads_fail > 0 {
            self.base_reads_fail -= 1;
            return Err("injected: the read of the base failed".into());
        }
        Ok(self.base.clone())
    }
    fn is_ancestor(&mut self, ancestor: &str, descendant: &str) -> Result<bool, String> {
        if self.compares_fail > 0 {
            self.compares_fail -= 1;
            return Err("injected: the compare failed".into());
        }
        Ok(self.ancestor(ancestor, descendant))
    }
    fn release_merge(&mut self) -> Result<(), String> {
        self.land_ref = None;
        Ok(())
    }
    fn land_ref(&mut self) -> Result<Option<LandRef>, String> {
        self.gate()?;
        Ok(self.land_ref.as_ref().map(|(commit, members)| LandRef { commit: commit.clone(), members: members.clone() }))
    }
    fn show(&mut self, pr: u64, state: &str, text: &str) {
        if state == "success" && text.contains("not tested together") {
            TOLD_PRS.with(|t| t.borrow_mut().insert(pr));
        }
        if text.contains("base branch is red") || text.contains("a test of the base branch, which holds a merge nothing tested together, said nothing") {
            RED_TOLD.with(|t| t.borrow_mut().insert(pr));
        }
    }
    fn tree(&mut self, sha: &str) -> Result<String, String> {
        if let Some((n, v)) = M::head_of(sha) {
            let p = &self.prs[&n];
            return Ok(match (&p.utd, p.ver == v) {
                (Some(u), true) => {
                    let mut c = u.clone();
                    c.push(item(n, v));
                    M::tree_of(&c)
                }
                _ => format!("head-{sha}"),
            });
        }
        Ok(M::tree_of(&self.commits.get(sha).ok_or("unknown commit")?.0))
    }
    fn build(&mut self, base_sha: &str, prs: &[Pr]) -> Result<(String, Vec<u64>), String> {
        if self.paused.is_some() {
            self.viol.push(format!("G5: a batch was built under a pause at t{}", self.now));
        }
        self.gate()?;
        let mut content = self.commits.get(base_sha).ok_or("unknown base")?.0.clone();
        let mut ok = Vec::new();
        for p in prs {
            let (n, v) = M::head_of(&p.head_sha).unwrap();
            if self.prs[&n].conflict {
                continue;
            }
            content.push(item(n, v));
            ok.push(n);
        }
        self.nc += 1;
        let sha = format!("s{}", self.nc);
        self.commits.insert(sha.clone(), (content, Some(base_sha.to_string())));
        self.after(Ok((sha, ok)))
    }
    fn start_test(&mut self, sha: &str, _slot: usize) -> Result<(), String> {
        if self.paused.is_some() {
            self.viol.push(format!("G5: a test was started under a pause at t{}", self.now));
        }
        self.gate()?;
        if !self.commits.contains_key(sha) {
            return Err("unknown".into());
        }
        let a = self.new_attempt(sha, true);
        self.tests.insert(sha.to_string(), vec![a]);
        let t = M::tree_of(&self.commits[sha].0);
        self.started_trees.insert(t);
        self.after(Ok(()))
    }
    fn fast_forward(&mut self, sha: &str, _: MoveToken) -> Result<bool, String> {
        if self.paused.is_some() || self.frozen.is_some() {
            self.viol.push(format!("G5: the base was moved under a {} at t{}", if self.paused.is_some() { "pause" } else { "freeze" }, self.now));
        }
        self.gate()?;
        // A merge commit of the queue's (`merge_commit`) is the one landing that is not a build.
        let merge = sha.starts_with('m');
        // An outside push can reach the base after the queue read it and before it moved it: in the scripted
        // story every time, and in a random story now and then.
        if merge && (RACE.with(|r| r.get()) || self.rng.pct(3)) {
            self.outside_push_bad_with_pr1();
        }
        if !self.ancestor(&self.base.clone(), sha) {
            return self.after(Ok(false));
        }
        if merge {
            self.combined += 1;
            if self.serial || !self.with_shapes {
                self.viol.push(format!("G1d: a merge commit (an untested combination) landed in a mode/config where it must not: serial={} shapes={}", self.serial, self.with_shapes));
            }
        }
        self.check_landing(sha, merge);
        self.base = sha.to_string();
        // The move applied and its answer is lost, the read that would tell fails, and someone pushes
        // on top before the queue looks again: whoever finds the base past the commit must tell it.
        if merge && self.rng.pct(if env("MQ_LOSTFF") { 50 } else { 3 }) {
            self.lost_ff += 1;
            self.base_reads_fail = self.rng.below(3) as u32;
            self.compares_fail = self.rng.below(3) as u32;
            if self.rng.pct(70) {
                let content = { let mut c = self.base_content(); c.push(900_700_000 + self.nc); c };
                self.nc += 1;
                let sha = format!("o{}", self.nc);
                self.commits.insert(sha.clone(), (content, Some(self.base.clone())));
                self.base = sha;
            }
            return Err("injected: write applied, answer lost".into());
        }
        self.after(Ok(true))
    }
    fn merge_commit(&mut self, base_sha: &str, tip: &str, members: &[u64]) -> Result<Option<String>, String> {
        if self.paused.is_some() {
            self.viol.push(format!("G5: a merge commit was made under a pause at t{}", self.now));
        }
        self.gate()?;
        let mut content = self.commits.get(base_sha).ok_or("unknown base")?.0.clone();
        let theirs = self.commits.get(tip).ok_or("unknown tip")?.0.clone();
        if theirs.iter().all(|i| content.contains(i)) {
            return self.after(Ok(Some(base_sha.to_string())));
        }
        for i in theirs {
            if !content.contains(&i) {
                content.push(i);
            }
        }
        self.nc += 1;
        let m = format!("m{}", self.nc);
        // On `base_sha`, whatever the base is by now: the first parent of the commit.
        self.commits.insert(m.clone(), (content, Some(base_sha.to_string())));
        self.land_ref = Some((m.clone(), members.to_vec()));
        self.after(Ok(Some(m)))
    }
    fn conflicts_with_base(&mut self, _b: &str, pr: &Pr) -> Result<bool, String> {
        Ok(self.prs[&pr.number].conflict)
    }
    fn eject(&mut self, pr: u64, why: &str) -> Result<(), String> {
        self.gate()?;
        let (just, v) = {
            let p = &self.prs[&pr];
            let base = self.base_content();
            let alone = self.hist.get(&item(pr, p.ver)).is_some_and(|h| h.0);
            let pair = self.pairs.keys().any(|(a, b)| (*a == pr && self.has_landed(*b) && base.iter().any(|i| is_pr(*i) && i / 1000 == *b)) || (*b == pr && self.has_landed(*a)));
            // Bad against a base that is good itself: what the base has makes it fail, so it is rightly out.
            let against_base = {
                let mut c = base.clone();
                c.push(item(pr, p.ver));
                !self.bad(&base) && self.bad(&c)
            };
            (p.conflict || alone || pair || against_base, p.ver)
        };
        let _ = v;
        let by_design = why.contains("dropped by bisection") || why.contains("splitting it again would use more");
        self.ejected.push((pr, why.to_string(), self.now, just || by_design));
        self.prs.get_mut(&pr).unwrap().labeled = false;
        self.after(Ok(()))
    }
    fn retry(&mut self, sha: &str) -> Result<bool, String> {
        self.gate()?;
        let used = self.retries_used.entry(sha.to_string()).or_default();
        if *used >= 3 {
            return self.after(Ok(false));
        }
        *used += 1;
        let a = self.new_attempt(sha, false);
        self.tests.get_mut(sha).ok_or("no test")?.push(a);
        self.after(Ok(true))
    }
    fn call_off(&mut self, _sha: &str) -> Result<(), String> {
        self.gate()?;
        self.after(Ok(()))
    }
    fn failures(&mut self, sha: &str) -> Result<Vec<String>, String> {
        let Some(a) = self.tests.get(sha).and_then(|v| v.last()).cloned() else { return Ok(vec![]) };
        if self.now < a.red_at {
            return Ok(vec![]);
        }
        Ok(match a.kind {
            Kind::Red => self.names(&self.commits[sha].0.clone()),
            Kind::Flaky => vec![format!("c{}", sha.len() % 3)],
            _ => vec![],
        })
    }
    fn shape(&mut self, prs: &[Pr]) -> Result<BTreeMap<u64, Shape>, String> {
        if !self.with_shapes {
            return Ok(BTreeMap::new());
        }
        Ok(prs.iter().map(|p| { let q = &self.prs[&p.number]; (p.number, Shape { scopes: q.scopes.iter().cloned().collect(), barrier: q.barrier, ..Shape::default() }) }).collect())
    }
}

fn run_case(seed: u64) -> Outcome {
    let mut r = Rng::new(seed);
    let mut cfg = config(&mut r, env("MQ_SERIAL"));
    if env("MQ_INDEP") && !cfg.lim.plan.independent() { cfg.lim.plan.mode = Mode::Parallel; cfg.desc.push_str(" (forced Parallel)"); }
    let lim = cfg.lim.clone();
    let no_ev = env("MQ_NOEV");
    let n = 1 + r.below(8);
    let independent = lim.plan.independent();
    // The modes where batches do not wait for each other are refused by `config validate` without scopes.
    let drawn = if independent { r.pct(65) } else { r.pct(40) };
    let with_shapes = independent || drawn;
    let flaky = !env("MQ_NOFLAKE") && r.pct(50);
    let mut m = world(&mut r, &lim, seed, n, with_shapes, flaky);
    // What a person stops (`MQ_PAUSE`, `MQ_FREEZE`): a window of steps each.
    let (pause_win, freeze_win) = windows(seed);
    COMBINED_PRS.with(|c| c.borrow_mut().clear());
    TOLD_PRS.with(|t| t.borrow_mut().clear());
    RED_TOLD.with(|t| t.borrow_mut().clear());
    let t_events = if no_ev { 0 } else { 5 + r.below(55) };
    let mut state = State::default();
    let mut saved = state.clone();
    let mut trace = vec![];
    let mut nev = 0;
    let mut idle_run = 0;
    let mut max_t = t_events + 1500;
    let mut retest_jumps = 0;
    let mut t = 0u64;
    while t < max_t {
        m.now = t;
        (m.paused, m.frozen) = (stopped(&pause_win, t, "pause"), stopped(&freeze_win, t, "freeze"));
        if t < t_events && r.pct(25) {
            nev += 1;
            let mut k = r.below(8);
            if let Ok(mask) = std::env::var("MQ_EV") { if !mask.split(',').any(|x| x == k.to_string()) { k = 99; } }
            let who = 1 + r.below(n);
            event(&mut m, &mut r, &mut state, &mut saved, &mut trace, t, k, who);
        }
        if t >= t_events {
            m.fail_in = None;
        }
        let before_viol = m.viol.len();
        let red_before = state.doubt.red.is_some();
        let res = step(&mut state, &mut m, &lim, t);
        count_red_base(&state, red_before, &res);
        if m.viol.len() > before_viol {
            trace.push(format!("t{t}: VIOLATION during step: {}", m.viol[before_viol..].join(" | ")));
        }
        COV.with(|c| { let k = match &res { Ok(d) => format!("{d:?}").split(|ch| ch == '(' || ch == ' ').next().unwrap_or("").to_string(), Err(_) => "Err".into() }; *c.borrow_mut().entry(k).or_insert(0u64) += 1; });
        if env("MQ_VERBOSE") { for b in state.builds() { trace.push(format!("      build {:?} on {} tip {} content {:?} scopes {:?} att {:?}", b.prs, b.base_sha, b.tip, m.commits.get(&b.tip).map(|c| c.0.clone()), b.scopes, m.tests.get(&b.tip).and_then(|v| v.last()))); } }
        trace.push(format!("t{t}: {:?} cur={:?} spec={:?} pend={:?} aside={:?} base={:?}", res.as_ref().map(|d| format!("{d:?}")), state.cur.as_ref().map(|b| (&b.prs, b.round)), state.spec.iter().map(|b| (&b.prs, b.round)).collect::<Vec<_>>(), state.pending.iter().map(|p| (&p.prs, &p.from)).collect::<Vec<_>>(), state.aside(), m.base_content()));
        // invariants: no PR in two places, slots unique
        let mut seen: Vec<u64> = state.flight_prs();
        seen.extend(state.pending.iter().flat_map(|p| p.prs.iter()));
        let nn = seen.len();
        seen.sort_unstable();
        seen.dedup();
        if nn != seen.len() {
            m.viol.push(format!("G4: a PR is in two places at t{t}: {:?} / {:?}", state.cur, state.pending));
        }
        let mut slots: Vec<usize> = state.builds().map(|b| b.slot).collect();
        slots.sort_unstable();
        let ns = slots.len();
        slots.dedup();
        if ns != slots.len() {
            m.viol.push(format!("G4: two batches on one slot at t{t}"));
        }
        // crash after the step: the writes happened, the state did not get saved
        if t < t_events && !env("MQ_NOCRASH") && r.pct(6) {
            trace.push(format!("t{t}: CRASH (state of this step lost)"));
            state = saved.clone();
        } else {
            saved = state.clone();
        }
        // Settled: nothing under test or waiting to be, and nothing a step can do (a pull request tried on a red base waits for it).
        let waiting_to_ask_again = matches!(res, Ok(Did::BaseInDoubt(..))) && state.doubt.unsure.is_some() && state.doubt.probe.is_none();
        if (matches!(res, Ok(Did::Idle | Did::Held(_))) || waiting_to_ask_again) && state.cur.is_none() && (state.pending.is_empty() || waiting_to_ask_again) {
            idle_run += 1;
        } else {
            idle_run = 0;
        }
        t += 1;
        if t >= t_events + 8 && idle_run >= 3 && (idle_run >= 100 || m.ready().is_ok_and(|r| r.is_empty())) {
            // A base known red is tested again from time to time (a flaky red heals by itself): time goes
            // on to that test, a few times, and the queue must be settled again after each.
            match asked_again_at(&state) {
                Some(next) if retest_jumps < 6 + 2 * n as u32 && next > t => {
                    t = next;
                    retest_jumps += 1;
                    idle_run = 0;
                    max_t = t + 1500;
                    trace.push(format!("t{t}: time goes on to the next test of the red base"));
                }
                _ => break,
            }
        }
    }
    m.now = t;
    let mut viol = m.viol.clone();
    viol.extend(told_violations());
    // A base the queue holds red (scopes that lied): it must be red in truth, and what waits must have been told.
    // Or a base a test of which said nothing: treated as a red one (one batch at a time, nobody blamed), and
    // what waits has been told.
    let red = state.doubt.red.is_some();
    let unsure = state.doubt.unsure.is_some();
    let red_told = RED_TOLD.with(|t| std::mem::take(&mut *t.borrow_mut()));
    // What the queue tried on that base and found red: it waits, and is told so.
    let tried: Vec<u64> = state.doubt.red.as_ref().map(|r| r.tried.iter().map(|x| x.pr).collect()).or_else(|| state.doubt.unsure.as_ref().map(|u| u.tried.iter().map(|x| x.pr).collect())).unwrap_or_default();
    if red {
        COV.with(|c| *c.borrow_mut().entry("RED_BASE_HELD".to_string()).or_insert(0u64) += 1);
        // A flaky red is a verdict once the retries are used (with none set, at once; the commit may have used
        // them up in an earlier test, a landed batch's tip is the base), as it is for a batch: the base is then
        // tested again later (15 minutes, then twice as long). In a world with no flaky runs it never happens.
        if !m.bad(&m.base_content()) && !flaky {
            viol.push("G2: the queue holds the base red though its content is good in truth".to_string());
        }
        for (n, p) in &m.prs {
            let landed = m.base_content().iter().any(|i| is_pr(*i) && i / 1000 == *n);
            if p.labeled && !p.closed && !landed && !p.own_red && !red_told.contains(n) {
                viol.push(format!("G3: PR {n} waits behind a base held red and was never told so"));
            }
        }
    }
    if unsure && !red {
        for (n, p) in &m.prs {
            let landed = m.base_content().iter().any(|i| is_pr(*i) && i / 1000 == *n);
            if p.labeled && !p.closed && !landed && !p.own_red && !red_told.contains(n) {
                viol.push(format!("G3: PR {n} waits behind a base a test of which said nothing and was never told so"));
            }
        }
    }
    if idle_run < 3 {
        viol.push(format!("G3: queue did not settle in 1500 steps after the events: cur={:?} spec={:?} pending={:?}", state.cur, state.spec, state.pending));
    }
    // final accounting
    let base = m.base_content();
    for (n, p) in &m.prs {
        let landed = base.iter().any(|i| is_pr(*i) && i / 1000 == *n);
        if p.labeled && !p.closed && !landed && !p.own_red && idle_run >= 3 && !tried.contains(n) {
            viol.push(format!("G3/G4: PR {n} is still labeled, not landed, not ejected, not red on its own checks, not tried on a red base, and the queue is idle (lost or stuck) [PR {:?}; told {:?}; doubt {:?}; aside {:?}]", p, state.shown.get(n), state.doubt, state.aside()));
        }
    }
    for (n, why, tt, just) in &m.ejected {
        if !just {
            viol.push(format!("G2: PR {n} ejected at t{tt} ({why}) though it is good in truth against everything landed by then"));
        }
    }
    Outcome { viol, trace, desc: format!("{} n={n} shapes={with_shapes} flaky={flaky} pairs={:?} mends={:?} combined={}", cfg.desc, m.pairs, m.prs.iter().filter(|(_, p)| p.mends).map(|(k, _)| *k).collect::<Vec<_>>(), m.combined), npr: n as usize, nev, landed: m.prs.keys().filter(|k| base.iter().any(|i| is_pr(*i) && i / 1000 == **k)).count(), ejected: m.ejected.len(), named: m.ejected.iter().filter(|e| e.1.contains("every part of its split passed")).count(), combined: m.combined }
}

/// What the run shows of a base known red: steps taken on it, steps with a pull request tried on it, landings on it.
fn count_red_base(state: &State, red_before: bool, res: &Result<Did, String>) {
    let Some(r) = state.doubt.red.as_ref() else { return };
    COV.with(|c| {
        let mut c = c.borrow_mut();
        *c.entry("RED_BASE_STEPS".to_string()).or_insert(0u64) += 1;
        if !r.tried.is_empty() {
            *c.entry("RED_BASE_TRIED_STEPS".to_string()).or_insert(0u64) += 1;
        }
        if red_before && matches!(res, Ok(Did::Merged(_) | Did::MergedKnown(_) | Did::MergedAsTested(..) | Did::MergedCombined(..))) {
            *c.entry("LANDED_ON_RED_BASE".to_string()).or_insert(0u64) += 1;
        }
    });
}

impl M {
    fn landed_s(&self, n: u64) -> bool {
        self.has_landed(n)
    }
}

/// G1-told: every pull request that landed in a combined landing was told so.
fn told_violations() -> Vec<String> {
    let combined = COMBINED_PRS.with(|c| std::mem::take(&mut *c.borrow_mut()));
    let told = TOLD_PRS.with(|t| std::mem::take(&mut *t.borrow_mut()));
    combined.difference(&told).map(|n| format!("G1-told: PR{n} landed in a combined landing and was never told that it was not tested together with what landed meanwhile")).collect()
}

/// Run the seeds `lo..hi` and say what happened; fails when any seed broke a guarantee.
fn sweep(lo: u64, hi: u64) {
    let mut fails: Vec<(u64, Outcome)> = vec![];
    let mut kinds: BTreeMap<String, (u64, u64)> = BTreeMap::new();
    let (mut tl, mut te, mut tc, mut tp, mut tn) = (0, 0, 0, 0, 0);
    for seed in lo..hi {
        let o = run_case(seed);
        tn += o.named;
        tl += o.landed;
        te += o.ejected;
        tc += o.combined;
        tp += o.npr;
        if !o.viol.is_empty() {
            for v in &o.viol {
                let k: String = v.chars().filter(|c| !c.is_ascii_digit()).take(60).collect();
                let e = kinds.entry(k).or_insert((0, seed));
                e.0 += 1;
            }
            fails.push((seed, o));
        }
    }
    println!("seeds {lo}..{hi}: {} failing; PRs {tp} landed {tl} ejections {te} (named the culprit by a split: {tn}) combined landings {tc}", fails.len());
    for (k, (c, s)) in &kinds {
        println!("  kind {k:?}: {c} (first seed {s})");
    }
    COV.with(|c| println!("COVERAGE {:?}", c.borrow()));
    fails.sort_by_key(|(_, o)| (o.npr, o.nev, o.trace.len()));
    let show: usize = std::env::var("MQ_SHOW").ok().and_then(|s| s.parse().ok()).unwrap_or(3);
    for (seed, o) in fails.iter().take(show) {
        println!("=== seed {seed} npr={} nev={} :: {}", o.npr, o.nev, o.desc);
        for v in &o.viol {
            println!("  VIOL {v}");
        }
        let lines: usize = std::env::var("MQ_LINES").ok().and_then(|s| s.parse().ok()).unwrap_or(120);
        for l in o.trace.iter().take(lines) {
            println!("   {l}");
        }
    }
    assert!(fails.is_empty(), "{} of the seeds {lo}..{hi} broke a guarantee, the first is {}", fails.len(), fails.first().map_or(0, |f| f.0));
}

#[test]
fn the_model_holds_over_a_fixed_set_of_seeds() {
    sweep(0, 3000);
}

/// `MQ_LO=0 MQ_HI=200000 cargo test --release --lib model -- --ignored --nocapture`
#[test]
#[ignore = "a long run: the seed range comes from MQ_LO and MQ_HI"]
fn the_model_holds_over_a_range_of_seeds_from_the_environment() {
    let lo: u64 = std::env::var("MQ_LO").ok().and_then(|s| s.parse().ok()).unwrap_or(0);
    let hi: u64 = std::env::var("MQ_HI").ok().and_then(|s| s.parse().ok()).unwrap_or(200_000);
    sweep(lo, hi);
}

mod events;
mod rng;
mod scripted;
mod world;
use events::{asked_again_at, event};
use rng::{env, windows, Rng};
use world::{config, world, Outcome};

