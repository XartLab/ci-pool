//! A base nobody has seen pass. Where batches that share no scope land by merge without having been
//! tested together (`parallel` and `isolated`), the scopes in the settings may be wrong, and then the
//! base holds a combination that is bad: every batch built on it fails, and a failure that is the
//! base's would take a good pull request out of the queue for nothing.
//!
//! So a batch that fails (CI says red) on a base that has such a merge in it is not blamed on its members
//! first. The base itself is tested once, as it is. Green: the merge is fine, and the batch is resolved
//! like any failed batch. Red: the base is red. A red base is no dead end: a pull request that mends it
//! is among those that wait, and has to be tested to land. So the queue goes on, one batch at a time,
//! nothing speculative and nothing beside it, each on the base as it is: a batch that is green lands (it
//! has shown that the base with it passes, which clears the doubt), and one that is red nobody is blamed
//! for: its members are told so once, and wait until the base or they change (`Red::tried`). The base is
//! tested again by itself from time to time. The need is shown by `ci-pool` and `ci-pool doctor` for a
//! person to mend the base or the scopes. A test of the base that says nothing (`Said::Unknown`) is not
//! a green one: the doubt stays and the base is tested again after the same time, and meanwhile it is
//! treated like a red one (`calmed`): the queue goes on one batch at a time, a batch that passes lands and
//! clears the doubt, and nobody is blamed for a failure on a base nobody can vouch for.
//!
//! "Seen pass" is counted in landings, not in time: each merge gets a number (`seq`), a batch notes how
//! many there were when it was built (`Build::seen`), so the batches built after a merge are the ones its
//! failure can be about, and a batch built after it that lands proves it.
use super::*;
use queue_settings::Mode;

/// How many landings by merge no test has seen are kept: the oldest is forgotten (proven, as far as the
/// queue can say) beyond that.
const LANDINGS_MAX: usize = 32;

/// A landing by merge that no test has seen yet.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Landed {
    pub seq: u64,
    /// The merge commit.
    pub commit: String,
    /// The pull requests it merged, and those that had landed meanwhile that it was not tested with.
    pub prs: Vec<u64>,
    pub with: Vec<u64>,
}

/// A test of the base as it is, started to tell a base that is red from a batch that is.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Probe {
    /// The base commit under test, and how many landings it holds (`Doubt::seq` then).
    pub commit: String,
    pub upto: u64,
    pub since: u64,
    /// How often its failed jobs were run again.
    pub tries: u32,
    pub slot: usize,
}

/// The base is red, and has been since these pull requests were merged together.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Red {
    pub commit: String,
    pub prs: Vec<u64>,
    pub since: u64,
    /// How often the base was tested again and was still red, and when it is tested next.
    #[serde(default)]
    pub retests: u32,
    #[serde(default)]
    pub next: u64,
    /// Pull requests tested on this red base (at these commits) and red: nobody is blamed, and they are not
    /// tested again on it. Gone when the base is not this one any more or a test of it passes.
    #[serde(default)]
    pub tried: Vec<Tried>,
}

/// How often a pull request is tested on a base in question at one commit and head before it is left until one of them
/// changes: a red on such a base is not always its own (a flaky run, or the base's), and the only pull request that
/// mends the base must not wait for ever for a run that went wrong.
pub const TRIED_MAX: u32 = 3;

/// A pull request that was tested on a red base, at this head commit, and was red.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Tried {
    pub pr: u64,
    /// Empty: any commit (a state written before heads were kept).
    pub head: String,
    /// How often it was tested on this base at this head and was red (a state written before this was kept: once).
    #[serde(default = "once")]
    pub tries: u32,
    /// The base was tested again and is still not green: it is tested once more (until `TRIED_MAX`), and is held
    /// again when that is red.
    #[serde(default)]
    pub due: bool,
}

fn once() -> u32 {
    1
}

/// A test of the base that said nothing, and when it is asked again (the same back-off as for a red base).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Unsure {
    pub commit: String,
    pub tries: u32,
    pub next: u64,
    /// Pull requests tested on this base (at these commits) and red: as for a red base, nobody is blamed.
    #[serde(default)]
    pub tried: Vec<Tried>,
}

impl Unsure {
    /// What a person is told.
    pub fn words(&self) -> String {
        format!("a test of the base branch, which holds a merge nothing tested together, said nothing {} time{} (cancelled again and again, silent or too slow): pull requests are tested on it one at a time and nobody is taken out for a failure on it, one that passes lands and clears the doubt, and the base itself is asked again from time to time", self.tries, if self.tries == 1 { "" } else { "s" })
    }

    /// What a pull request that was tested on this base and was red is told, once.
    pub fn tried_words(&self) -> String {
        format!("a test of the base branch, which holds a merge nothing tested together, said nothing: tested with it and still red, so it waits (its own change may be at fault as well, and nobody can say while the base is not known: it is tested once more when a test of the base answers or the base changes, or when this pull request does; until then it is tested again whenever the base is asked again and says nothing, {TRIED_MAX} times in all)")
    }

    /// What one that was red on it {TRIED_MAX} times is told: it is left.
    pub fn spent_words(&self) -> String {
        format!("a test of the base branch, which holds a merge nothing tested together, said nothing: tested with it {TRIED_MAX} times and red each time, so it is not tested again on it (its own change may be at fault as well): it is tested once more when a test of the base answers or the base changes, or when this pull request does; to test it now, push a commit to it (git commit --allow-empty -m retest && git push)")
    }
}

/// Seconds before a base known red is tested again (a red can be a flaky one): the first time, then
/// twice as long each time, at most six hours.
fn retest_after(retests: u32) -> u64 {
    (900u64 << retests.min(5)).min(6 * 3600)
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Doubt {
    /// How many landings by merge there have been.
    #[serde(default)]
    pub seq: u64,
    #[serde(default)]
    pub landings: Vec<Landed>,
    #[serde(default)]
    pub probe: Option<Probe>,
    #[serde(default)]
    pub red: Option<Red>,
    #[serde(default)]
    pub unsure: Option<Unsure>,
}

/// The `doubt` key of a state: this record, or what the version before kept under the name (a list of numbers), which is nothing.
pub(super) fn read_key<'de, D: serde::Deserializer<'de>>(d: D) -> Result<Doubt, D::Error> {
    let v = serde_json::Value::deserialize(d)?;
    if v.is_array() {
        return Ok(Doubt::default());
    }
    serde_json::from_value(v).map_err(serde::de::Error::custom)
}

/// "#3, #5 and 2 more".
fn named(prs: &[u64]) -> String {
    let shown: Vec<String> = prs.iter().take(6).map(|n| format!("#{n}")).collect();
    match prs.len().saturating_sub(6) {
        0 => shown.join(", "),
        more => format!("{} and {more} more", shown.join(", ")),
    }
}

impl Red {
    /// What a person is told.
    pub fn words(&self) -> String {
        if self.prs.is_empty() {
            return "the base branch is red and the queue cannot say since which merge: it lost its state, which held what it merged without a test together; pull requests are tested on it one at a time, and one that passes lands and mends it; the base itself is tested again from time to time".to_string();
        }
        format!("the base branch is red since the merge of {} that nothing tested together: pull requests are tested on it one at a time, and one that passes lands and mends it; the base itself is tested again from time to time (a merge of pull requests that share no scope is what the scopes in [queue.scopes.files] promise is safe: they may be wrong)", named(&self.prs))
    }

    /// What a pull request that was tested on this base and was red is told, once.
    pub fn tried_words(&self) -> String {
        format!("{}; tested with it and still red, so it waits (its own change may be at fault as well, which is found out when the base is green again: it is tested once more then, or when this pull request changes; until then it is tested again whenever the base is tested again and is still red, {TRIED_MAX} times in all)", self.since_words())
    }

    /// What one that was red on it {TRIED_MAX} times is told: it is left.
    pub fn spent_words(&self) -> String {
        format!("{}; tested with it {TRIED_MAX} times and red each time, so it is not tested again on it (its own change may be at fault as well): it is tested once more when the base is green or changes, or when this pull request does; to test it now, push a commit to it (git commit --allow-empty -m retest && git push)", self.since_words())
    }

    fn since_words(&self) -> String {
        if self.prs.is_empty() { "the base branch is red".to_string() } else { format!("the base branch is red since the merge of {}", named(&self.prs)) }
    }
}

impl Doubt {
    /// Why what waits is held back, when it is: while the base is tested for the first time. A base known
    /// red, or one whose test said nothing, holds nothing back (`calmed`).
    pub fn why(&self) -> Option<String> {
        match (&self.red, &self.probe, &self.unsure) {
            (None, Some(_), None) => Some("a batch failed on a base that holds a merge nothing tested together: the base is tested as it is before anybody is taken out".to_string()),
            _ => None,
        }
    }

    /// Whether the base is known red or unanswered: one batch at a time, nobody blamed.
    pub fn calm(&self) -> bool {
        self.red.is_some() || self.unsure.is_some()
    }

    /// What every pull request that waits is told while the base is in question.
    pub fn notice(&self) -> Option<String> {
        self.red.as_ref().map(Red::words).or_else(|| self.unsure.as_ref().map(Unsure::words))
    }
}

impl State {
    /// A queue that starts empty because its state was lost. What it merged without testing together is lost
    /// with it, so the first failure on the base it finds is doubted as if a merge nobody saw pass were on it.
    pub fn lost() -> State {
        let mut s = State { recover: true, ..State::default() };
        s.doubt.landings.push(Landed { seq: 0, commit: String::new(), prs: Vec::new(), with: Vec::new() });
        s
    }

    /// A merge of `prs` into a base that held `with` is on the base now, and no test has seen it.
    pub(super) fn doubt_landing(&mut self, commit: String, prs: Vec<u64>, with: Vec<u64>) {
        self.doubt.seq += 1;
        let seq = self.doubt.seq;
        self.doubt.landings.push(Landed { seq, commit, prs, with });
        while self.doubt.landings.len() > LANDINGS_MAX {
            self.doubt.landings.remove(0);
        }
    }

    /// A batch built on a base that held these landings was tested and landed: what it passed on held
    /// them, so they have been seen pass.
    pub(super) fn proven_by(&mut self, root: &Build) {
        self.doubt.landings.retain(|l| l.seq > root.seen);
    }

    /// Whether what CI said of this batch is said of a base that a landing whose outcome is not known may hold:
    /// the batch was started under it, or it is not on the base the merge was made on. While that is so nobody
    /// is blamed on a red (`verdict::judge` waits): once the landing is recorded `doubts` sees it, once it is given up
    /// the red is of the base as it is.
    pub fn unsettled(&self, b: &Build) -> bool {
        let Some(p) = &self.prepared else { return false };
        let root = self.root_of(&b.tip).unwrap_or(b);
        root.started_under.as_deref() == Some(p.merge.as_str()) || root.base_sha != p.base
    }

    /// Whether a failure of this batch may be the base's: it was built (and tested) after a merge no
    /// test has seen.
    pub fn doubts(&self, b: &Build) -> bool {
        let root = self.root_of(&b.tip).unwrap_or(b);
        self.doubt.landings.iter().any(|l| l.seq <= root.seen)
    }
}

/// A batch failed on a base that holds a merge nothing tested together: its members wait (with what
/// was built on it) instead of being taken out, and the base is tested as it is unless that is
/// being done or is known.
pub(super) fn hold(state: &mut State, hub: &mut dyn Hub, b: &Build, now: u64) -> Result<Did, String> {
    // A pause made since the step began: nothing is called off or started, the red is read again once it is lifted.
    if let Some(why) = freeze::paused_now(hub) {
        return Ok(Did::Paused(why));
    }
    let above = state.above(&b.tip);
    for a in &above {
        hub.call_off(&a.tip)?;
    }
    let held: Vec<Build> = std::iter::once(b.clone()).chain(above).collect();
    for x in &held {
        state.take(&x.tip);
    }
    if state.doubt.red.is_none() && state.doubt.probe.is_none() && state.doubt.unsure.is_none() {
        let commit = hub.base_sha()?;
        let slot = state.free_slot();
        hub.start_test(&commit, slot)?;
        state.doubt.probe = Some(Probe { commit, upto: state.doubt.seq, since: now, tries: 0, slot });
    }
    // Back at the front of the queue in the order they were.
    for x in held.iter().rev() {
        let part = state.again(x);
        state.pending.push_front(part);
    }
    let prs: Vec<u64> = held.iter().flat_map(|x| x.prs.iter().copied()).collect();
    let why = state.doubt.notice().or_else(|| state.doubt.why()).unwrap_or_default();
    Ok(Did::BaseInDoubt(prs, why))
}

/// What the test of the base said.
enum Said {
    Wait,
    Green,
    Red,
    /// Nothing that can be told: cancelled again and again, silent, or too slow.
    Unknown,
}

/// The test of the base, read like that of a batch (`verdict::read`): failed jobs and cancelled runs are run
/// again as often as the settings allow, a silent or slow one tells nothing.
fn read(state: &mut State, hub: &mut dyn Hub, lim: &Limits, now: u64, p: &Probe) -> Result<(Said, Option<Did>), String> {
    let age = now.saturating_sub(p.since);
    let timed_out = lim.timeout_secs > 0 && age > lim.timeout_secs;
    let again = |state: &mut State, hub: &mut dyn Hub| -> Result<Option<Did>, String> {
        // A run is no test the queue may ask for under a pause that began since the step did.
        if let Some(why) = freeze::paused_now(hub) {
            return Ok(Some(Did::Paused(why)));
        }
        if !hub.retry(&p.commit)? {
            return Ok(None);
        }
        let tries = p.tries + 1;
        if let Some(x) = state.doubt.probe.as_mut() {
            x.tries = tries;
        }
        Ok(Some(Did::BaseInDoubt(Vec::new(), format!("the base branch is tested again (attempt {tries} of {})", lim.retries))))
    };
    Ok(match hub.runs(&p.commit)? {
        Verdict::Green => (Said::Green, None),
        Verdict::Red if lim.retries > 0 && !timed_out && hub.going(&p.commit)? => (Said::Wait, None),
        Verdict::Red if p.tries < lim.retries => match again(state, hub)? {
            Some(d) => (Said::Wait, Some(d)),
            None => (Said::Red, None),
        },
        Verdict::Red => (Said::Red, None),
        Verdict::Interrupted if lim.retries > 0 && p.tries >= lim.retries => (Said::Unknown, None),
        Verdict::Interrupted => match again(state, hub)? {
            Some(d) => (Said::Wait, Some(d)),
            None => (Said::Unknown, None),
        },
        Verdict::Pending if timed_out => (Said::Unknown, None),
        Verdict::Nothing if lim.no_ci_secs > 0 && age > lim.no_ci_secs => (Said::Unknown, None),
        Verdict::Pending | Verdict::Nothing => (Said::Wait, None),
    })
}

/// Every step: a base known red that is not the base any more is not known red any more (the merge stays
/// in doubt: a batch that fails on the new base has it tested again), and one that is still the base is
/// tested again when its time comes (a flaky red heals by itself); and the test of the base, when there
/// is one, is read. Green: the merges it holds have been seen pass. Red: the base is red.
pub(super) fn watch(state: &mut State, hub: &mut dyn Hub, lim: &Limits, now: u64) -> Result<Option<Did>, String> {
    let mut began = false;
    if let Some(u) = state.doubt.unsure.clone() {
        if hub.base_sha()? != u.commit {
            state.doubt.unsure = None;
        } else if state.doubt.probe.is_none() && now >= u.next {
            if let Some(why) = freeze::paused_now(hub) {
                return Ok(Some(Did::Paused(why)));
            }
            let slot = state.free_slot();
            hub.start_test(&u.commit, slot)?;
            state.doubt.probe = Some(Probe { commit: u.commit, upto: state.doubt.seq, since: now, tries: 0, slot });
            began = true;
        }
    }
    if let Some(r) = state.doubt.red.clone() {
        if hub.base_sha()? != r.commit {
            state.doubt.red = None;
        } else if state.doubt.probe.is_none() && now >= r.next {
            if let Some(why) = freeze::paused_now(hub) {
                return Ok(Some(Did::Paused(why)));
            }
            let slot = state.free_slot();
            hub.start_test(&r.commit, slot)?;
            state.doubt.probe = Some(Probe { commit: r.commit, upto: state.doubt.seq, since: now, tries: 0, slot });
            began = true;
        }
    }
    // What a run of the commit says is read in the step after the test was asked for: right after, the list may
    // still show the runs the commit had (it is tested again when it was tested before).
    if began {
        return Ok(None);
    }
    let Some(p) = state.doubt.probe.clone() else { return Ok(None) };
    let (said, did) = read(state, hub, lim, now, &p)?;
    if did.is_some() {
        return Ok(did);
    }
    let covered = |l: &Landed| l.seq <= p.upto;
    // A test of a base already known red that says nothing keeps it red: it is tested again later.
    let known = state.doubt.red.clone().filter(|r| r.commit == p.commit);
    match said {
        Said::Wait => {}
        Said::Unknown if known.is_some() => {
            state.doubt.probe = None;
            state.doubt.red = known.map(|mut r| {
                release(&mut r.tried);
                Red { retests: r.retests + 1, next: now + retest_after(r.retests + 1), ..r }
            });
        }
        // Nothing was said: the base is not green, and the doubt stays. It is asked again after the time a
        // red base is, longer each time.
        Said::Unknown => {
            let tries = state.doubt.unsure.as_ref().filter(|u| u.commit == p.commit).map_or(0, |u| u.tries) + 1;
            state.doubt.probe = None;
            let mut tried = state.doubt.unsure.as_ref().filter(|u| u.commit == p.commit).map(|u| u.tried.clone()).unwrap_or_default();
            release(&mut tried);
            state.doubt.unsure = Some(Unsure { commit: p.commit, tries, next: now + retest_after(tries - 1), tried });
        }
        Said::Green => {
            state.doubt.probe = None;
            state.doubt.red = None;
            state.doubt.unsure = None;
            state.doubt.landings.retain(|l| !covered(l));
        }
        Said::Red if known.is_some() => {
            state.doubt.probe = None;
            state.doubt.red = known.map(|mut r| {
                release(&mut r.tried);
                Red { retests: r.retests + 1, next: now + retest_after(r.retests + 1), ..r }
            });
        }
        Said::Red => {
            let mut prs: Vec<u64> = state.doubt.landings.iter().filter(|l| covered(l)).flat_map(|l| l.prs.iter().chain(&l.with).copied()).collect();
            prs.sort_unstable();
            prs.dedup();
            state.doubt.probe = None;
            state.doubt.unsure = None;
            state.doubt.red = Some(Red { commit: p.commit, prs, since: now, retests: 0, next: now + retest_after(0), tried: Vec::new() });
        }
    }
    Ok(None)
}

/// Nothing new starts while the base is tested for the first time: every waiting pull request is told why.
/// A base known red or unanswered holds nothing back: see `calmed`.
pub(super) fn hold_queue(state: &mut State, hub: &mut dyn Hub, queued: &[Pr]) -> Option<Did> {
    let why = state.doubt.why()?;
    let flight = state.flight_prs();
    let waiting: Vec<u64> = queued.iter().map(|p| p.number).filter(|n| !flight.contains(n)).collect();
    if waiting.is_empty() {
        return None;
    }
    let held: Vec<(u64, String)> = waiting.iter().map(|n| (*n, why.clone())).collect();
    gate::announce(state, hub, queued, &held, &HashMap::new());
    Some(Did::BaseInDoubt(waiting, why))
}

/// What the settings come to while the base is known red: one batch at a time on the base as it is,
/// nothing speculative, no batch beside another. The size and how a failed batch is cut stay.
pub(super) fn calmed(lim: &Limits) -> Limits {
    Limits { plan: Plan { parallel: 1, follow_pool: false, pool_free: None, mode: Mode::Serial, skip_intermediate: false, group: false, ..lim.plan.clone() }, ..lim.clone() }
}

/// A batch that was red on a base in question (known red, or one whose test said nothing) is no one's fault
/// that can be told: its members wait, are told once, and are not tested again on this base at these commits.
/// Everything built on it goes back to the queue.
pub(super) fn wait_red(state: &mut State, hub: &mut dyn Hub, b: &Build, above: &[Build]) -> Result<Did, String> {
    let Some((tried, why, spent)) = state.doubt.tried_of() else { return Err("a batch waits for a base in question that is not known".into()) };
    let mut told = Vec::new();
    for (i, n) in b.prs.iter().enumerate() {
        let head = b.heads.get(i).cloned().unwrap_or_default();
        let tries = match tried.iter_mut().find(|t| t.pr == *n && t.head == head) {
            Some(t) => {
                t.tries += 1;
                t.due = false;
                t.tries
            }
            None => {
                tried.push(Tried { pr: *n, head: head.clone(), tries: 1, due: false });
                1
            }
        };
        told.push((Pr { number: *n, head_sha: head }, if tries >= TRIED_MAX { spent.clone() } else { why.clone() }));
    }
    for (p, words) in &told {
        gate::tell(state, hub, p, words);
    }
    split::finish(state, b, above);
    Ok(Did::BaseInDoubt(b.prs.clone(), why))
}

/// The base was tested again and is still not green: what was tried on it is tested once more (up to `TRIED_MAX` times at
/// one commit and head), so the pull request that would mend it is not left for a run that went wrong.
fn release(tried: &mut [Tried]) {
    for t in tried.iter_mut().filter(|t| t.tries < TRIED_MAX) {
        t.due = true;
    }
}

/// The queued pull requests that were red on this base in question at the commit they are at now and are not due to
/// be tested again, with what each is told; those that left the queue or changed are forgotten.
pub(super) fn tried_held(state: &mut State, queued: &[Pr]) -> Vec<(u64, String)> {
    let Some((tried, why, spent)) = state.doubt.tried_of() else { return Vec::new() };
    tried.retain(|t| queued.iter().any(|p| p.number == t.pr && (t.head.is_empty() || p.head_sha == t.head)));
    tried.iter().filter(|t| !t.due).map(|t| (t.pr, if t.tries >= TRIED_MAX { spent.clone() } else { why.clone() })).collect()
}

impl Doubt {
    /// Who was tried on the base in question, and what each is told (once, and when it is left): a base known red, else
    /// one that said nothing.
    fn tried_of(&mut self) -> Option<(&mut Vec<Tried>, String, String)> {
        if let Some(r) = self.red.as_mut() {
            let (why, spent) = (r.tried_words(), r.spent_words());
            return Some((&mut r.tried, why, spent));
        }
        let u = self.unsure.as_mut()?;
        let (why, spent) = (u.tried_words(), u.spent_words());
        Some((&mut u.tried, why, spent))
    }
}

impl State {
    /// Whether a batch was tested on the base as it is now known to be red, or not to be known (it stands on a
    /// batch that was built on it, or on it itself).
    pub(super) fn on_red_base(&self, b: &Build) -> bool {
        let root = self.root_of(&b.tip).unwrap_or(b);
        self.doubt.red.as_ref().is_some_and(|r| r.commit == root.base_sha) || self.doubt.unsure.as_ref().is_some_and(|u| u.commit == root.base_sha)
    }
}
