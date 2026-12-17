//! What the queue shows on a pull request: a check run that says where it stands, labels that
//! follow its state, one comment kept up to date, and a machine-readable report in that comment.
//!
//! Two halves. `stage` and `view` are pure: from the queue's state (and what the last pass did)
//! to what the pull request should show. `apply` makes GitHub match it through a `Sink`, only for
//! the parts that changed since the last time, so a second call with the same view makes no call.
use crate::core::{Build, Part, Refusal};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque};

/// Name of the check run (and the title of the comment) the queue keeps on each pull request.
pub const CHECK_NAME: &str = "ci-pool merge queue";
/// The comment is found again by this marker when the memory of its id was lost.
pub const REPORT_MARK: &str = "<!-- ci-pool:report ";

pub use queue_settings::{Settings, StatusComments as Comments};

pub mod evidence;
pub mod progress;

/// Why a pull request left the queue without merging, as a code a script can read.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Reason {
    CiFailed,
    ChecksTimeout,
    NoCi,
    ChecksInterrupted,
    MergeConflict,
    /// Gone from the queue without the queue taking it out: label removed, closed, made a draft.
    PrDequeued,
    /// More failed attempts to split a failed batch than allowed.
    BisectionCap,
    /// A split's last round had no check left to test it: the pull request left untested.
    BisectionElimination,
    /// A pull request below it in its stack left the queue, so it could not land either.
    StackPredecessorDequeued,
    Other,
}

impl Reason {
    pub fn code(self) -> &'static str {
        match self {
            Reason::CiFailed => "ci-failed",
            Reason::ChecksTimeout => "checks-timeout",
            Reason::NoCi => "no-ci",
            Reason::ChecksInterrupted => "checks-interrupted",
            Reason::MergeConflict => "merge-conflict",
            Reason::PrDequeued => "pr-dequeued",
            Reason::BisectionCap => "bisection-cap",
            Reason::BisectionElimination => "dropped-by-bisection-elimination",
            Reason::StackPredecessorDequeued => "stack-predecessor-dequeued",
            Reason::Other => "other",
        }
    }
    /// The words the queue's own reasons (core.rs) are written in, read back as a code.
    pub fn classify(why: &str) -> Reason {
        let w = why.to_lowercase();
        if w.starts_with(crate::stacks::CASCADE) {
            Reason::StackPredecessorDequeued
        } else if w.contains("bisection elimination") {
            Reason::BisectionElimination
        } else if w.contains("splitting") && w.contains("attempts") {
            Reason::BisectionCap
        } else if w.contains("did not finish in time") {
            Reason::ChecksTimeout
        } else if w.contains("no workflow ran") {
            Reason::NoCi
        } else if w.contains("cancelled") {
            Reason::ChecksInterrupted
        } else if w.contains("conflict") {
            Reason::MergeConflict
        } else if w.contains("ci failed") || w.contains("already failed") {
            Reason::CiFailed
        } else {
            Reason::Other
        }
    }
    /// Whether the reason is about what CI said on the merged result, so the runs of the batch
    /// are what explains it.
    pub fn is_ci(self) -> bool {
        matches!(self, Reason::CiFailed | Reason::ChecksTimeout | Reason::NoCi | Reason::ChecksInterrupted | Reason::BisectionCap)
    }
}

/// Where one pull request stands.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Stage {
    /// In the queue, no batch yet. Position counts from the batch being tested.
    Queued { position: usize, of: usize, eta: Option<u64> },
    /// Part of a failed batch, or a later batch, waiting for the test branch to be free.
    Slot { position: usize, of: usize, eta: Option<u64>, bisecting: bool, yielded: bool },
    /// In the queue again, with no batch yet: the batch under its own failed and its test was stopped.
    BehindFailed { position: usize, of: usize, eta: Option<u64> },
    Testing { batch: Vec<u64>, attempt: u32, eta: Option<u64>, bisecting: bool, tip: String },
    Held(String),
    /// The queue cannot work on this repository: the whole words, with what a person does.
    Failing(String),
    /// Tested and green, and a freeze holds the batch back until it lifts.
    Frozen(String),
    /// Tested and green, waiting for the merge window to open.
    Window(String),
    /// The queue is paused: nothing is tested and nothing lands.
    Paused(String),
    Refused { why: String, tries: u32, wait: u64 },
    /// `combined`: landed by merging into a base that had moved, so what landed was not tested
    /// together with what landed before it (`mode = "parallel"` or `"isolated"`).
    /// `squashed`: as this commit, written by a squash (GitHub shows the pull request closed, not merged).
    Merged { nothing_landed: bool, batch: Vec<u64>, combined: bool, squashed: Option<String> },
    /// Out of the queue. `evidence` is one line per run that explains the reason.
    Dequeued { reason: Reason, why: String, evidence: Vec<String> },
}

/// The commit a squash landed pull request `n` as, from what the queue owes or finished
/// (`core::owe::landed`: pull request, head, commit), at `head` when given.
pub fn squash_of(landed: &[(u64, String, String)], n: u64, head: Option<&str>) -> Option<String> {
    landed.iter().find(|l| l.0 == n && head.is_none_or(|h| h == l.1)).map(|l| l.2.clone())
}

/// What a pull request shows that left the queue by no step of this pass: landed, when the queue
/// landed its squash at `head` (a pass cut after the landing), else taken out, for `why`.
pub fn left(landed: &[(u64, String, String)], n: u64, head: &str, why: &str) -> Stage {
    match squash_of(landed, n, Some(head)) {
        Some(c) => Stage::Merged { nothing_landed: false, batch: vec![n], combined: false, squashed: Some(c) },
        None => Stage::Dequeued { reason: Reason::PrDequeued, why: why.to_string(), evidence: Vec::new() },
    }
}

impl Stage {
    pub fn is_outcome(&self) -> bool {
        matches!(self, Stage::Merged { .. } | Stage::Dequeued { .. })
    }
    pub fn code(&self) -> &'static str {
        match self {
            Stage::Queued { .. } => "queued",
            Stage::Slot { .. } => "waiting-for-slot",
            Stage::BehindFailed { .. } => "queued",
            Stage::Testing { bisecting: true, .. } => "bisecting",
            Stage::Testing { .. } => "testing",
            Stage::Held(_) => "held",
            Stage::Failing(_) => "failing",
            Stage::Frozen(_) => "frozen",
            Stage::Window(_) => "waiting_schedule",
            Stage::Paused(_) => "paused",
            Stage::Refused { .. } => "refused",
            Stage::Merged { .. } => "merged",
            Stage::Dequeued { .. } => "dequeued",
        }
    }
}

/// What a person or the clock has stopped, with the words that say why.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Hold<'a> {
    /// Everything: nothing is tested, nothing lands.
    Paused(&'a str),
    /// The batch that went green waits for a freeze to lift.
    Frozen(&'a str),
    /// The batch that went green waits for its merge window.
    Window(&'a str),
}

/// What `stage` needs to know about the queue.
pub struct Snapshot<'a> {
    /// Every pull request carrying the label, oldest first.
    pub ready: &'a [u64],
    /// The batches under test, the one on the base first.
    pub builds: Vec<&'a Build>,
    pub pending: &'a VecDeque<Part>,
    /// Held pull requests with the reason they were last told (`State::shown`).
    pub held: &'a BTreeMap<u64, (String, String)>,
    pub hold: Option<Hold<'a>>,
    /// Set once the queue has told its batch it cannot work (`core::failing::members_words`).
    pub failing: Option<&'a str>,
    /// Pull requests whose test gave way to ones that can land now.
    pub yielded: &'a BTreeSet<u64>,
    /// Pull requests whose test was stopped because a batch under theirs failed.
    pub ahead_failed: &'a BTreeSet<u64>,
    pub refusal: Option<&'a Refusal>,
    /// Pull requests that were in a batch that failed and was split.
    pub bisecting: &'a BTreeSet<u64>,
    /// How long a batch has taken to test and land, on average. None before the first.
    pub avg_run: Option<u64>,
    pub batch_max: usize,
    pub now: u64,
}

/// Where a pull request stands in the queue; None when it is not in it.
pub fn stage(s: &Snapshot, pr: u64) -> Option<Stage> {
    Standing::new(s).stage(pr)
}

/// What `stage` works out about the whole queue, once for a pass: asked for each of thousands of
/// queued pull requests, the same work done again for each would be quadratic.
pub struct Standing<'a> {
    s: &'a Snapshot<'a>,
    ready: HashSet<u64>,
    pend: HashMap<u64, usize>,
    pend_len: usize,
    rest: HashMap<u64, usize>,
    rest_len: usize,
}

impl<'a> Standing<'a> {
    pub fn new(s: &'a Snapshot<'a>) -> Standing<'a> {
        let pend: Vec<u64> = s.pending.iter().flat_map(|g| g.prs.iter()).copied().collect();
        let pend_set: HashSet<u64> = pend.iter().copied().collect();
        let rest: Vec<u64> = s.ready.iter().copied().filter(|n| !pend_set.contains(n) && !s.builds.iter().any(|b| b.prs.contains(n)) && !s.held.contains_key(n)).collect();
        let index = |v: &[u64]| -> HashMap<u64, usize> {
            let mut m = HashMap::with_capacity(v.len());
            for (i, n) in v.iter().enumerate() {
                m.entry(*n).or_insert(i);
            }
            m
        };
        Standing { s, ready: s.ready.iter().copied().collect(), pend_len: pend.len(), pend: index(&pend), rest_len: rest.len(), rest: index(&rest) }
    }

    pub fn stage(&self, pr: u64) -> Option<Stage> {
        let s = self.s;
        let elapsed = |b: &Build| s.now.saturating_sub(b.started);
        if let Some(b) = s.builds.iter().find(|b| b.prs.contains(&pr)) {
            // A step that keeps failing says so on the members of the batch: it is no waiting for CI.
            if let Some(w) = s.failing {
                return Some(Stage::Failing(w.to_string()));
            }
            if let Some(r) = s.refusal {
                return Some(Stage::Refused { why: r.why.clone(), tries: r.tries, wait: r.until.saturating_sub(s.now) });
            }
            match s.hold {
                Some(Hold::Frozen(w)) => return Some(Stage::Frozen(w.to_string())),
                Some(Hold::Window(w)) => return Some(Stage::Window(w.to_string())),
                Some(Hold::Paused(w)) => return Some(Stage::Paused(w.to_string())),
                None => {}
            }
            let eta = s.avg_run.map(|a| a.saturating_sub(elapsed(b)));
            return Some(Stage::Testing { batch: b.prs.clone(), attempt: b.tries + 1, eta, bisecting: b.round > 0 || s.bisecting.contains(&pr), tip: b.tip.clone() });
        }
        if let Some(Hold::Paused(reason)) = s.hold {
            return self.ready.contains(&pr).then(|| Stage::Paused(reason.to_string()));
        }
        let batches_ahead = |own_batches_before: usize| s.builds.len() + own_batches_before;
        let oldest = s.builds.first().map(|b| elapsed(b)).unwrap_or(0);
        let eta = |batches: usize| s.avg_run.map(|a| (batches as u64 * a).saturating_sub(oldest));
        let cur_n: usize = s.builds.iter().map(|b| b.prs.len()).sum();
        let of = cur_n + self.pend_len + self.rest_len;
        if let Some(i) = self.pend.get(&pr).copied() {
            let before = s.pending.iter().take_while(|g| !g.prs.contains(&pr)).count();
            return Some(Stage::Slot { position: cur_n + i + 1, of, eta: eta(batches_ahead(before) + 1), bisecting: s.bisecting.contains(&pr), yielded: s.yielded.contains(&pr) });
        }
        if let Some((_, why)) = s.held.get(&pr) {
            return self.ready.contains(&pr).then(|| Stage::Held(why.clone()));
        }
        let i = self.rest.get(&pr).copied()?;
        let own = i / s.batch_max.max(1);
        let (position, eta) = (cur_n + self.pend_len + i + 1, eta(batches_ahead(s.pending.len()) + own + 1));
        if s.ahead_failed.contains(&pr) {
            return Some(Stage::BehindFailed { position, of, eta });
        }
        Some(Stage::Queued { position, of, eta })
    }
}

/// "about 12 min" for a count of seconds.
pub fn span(secs: u64) -> String {
    match secs {
        0..=59 => "less than a minute".into(),
        60..=5399 => format!("about {} min", secs.div_ceil(60)),
        _ => format!("about {:.1} h", secs as f64 / 3600.0),
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Check {
    pub title: String,
    pub summary: String,
    /// None: the check is still in progress.
    pub conclusion: Option<&'static str>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct View {
    pub check: Check,
    pub labels: BTreeSet<String>,
    /// The whole comment, report included.
    pub comment: String,
    /// The report alone, for status.json.
    pub report: Value,
}

fn list(prs: &[u64]) -> String {
    prs.iter().map(|n| format!("#{n}")).collect::<Vec<_>>().join(", ")
}

/// What pull request `pr` should show in `stage`. `label` is the label that queues a pull request,
/// named in the words telling the author how to try again.
pub fn view(set: &Settings, label: &str, pr: u64, stage: &Stage) -> View {
    let mut labels: BTreeSet<String> = BTreeSet::new();
    let add = |labels: &mut BTreeSet<String>, l: &str| {
        if !l.is_empty() {
            labels.insert(l.to_string());
        }
    };
    let mut report = json!({"v": 1, "pr": pr, "state": stage.code()});
    let (title, body, conclusion): (String, String, Option<&'static str>) = match stage {
        Stage::Queued { position, of, eta } => {
            add(&mut labels, &set.queued_label);
            report["position"] = json!(position);
            report["queue_size"] = json!(of);
            report["eta_secs"] = json!(eta);
            let mut t = format!("Position {position} of {of} in the merge queue.");
            if let Some(e) = eta {
                t.push_str(&format!(" Estimated time to merge: {}.", span(*e)));
            }
            ("In merge queue".into(), t, None)
        }
        Stage::BehindFailed { position, of, eta } => {
            add(&mut labels, &set.queued_label);
            report["position"] = json!(position);
            report["queue_size"] = json!(of);
            report["eta_secs"] = json!(eta);
            report["reason"] = json!("batch-ahead-failed");
            let mut t = format!("Position {position} of {of} in the merge queue. Its test was stopped (batch-ahead-failed): a batch ahead of it failed, and it is tested again without that batch.");
            if let Some(e) = eta {
                t.push_str(&format!(" Estimated time to merge: {}.", span(*e)));
            }
            ("In merge queue".into(), t, None)
        }
        Stage::Slot { position, of, eta, bisecting, yielded } => {
            add(&mut labels, &set.queued_label);
            if *bisecting {
                add(&mut labels, &set.checking_label);
            }
            report["position"] = json!(position);
            report["queue_size"] = json!(of);
            report["eta_secs"] = json!(eta);
            let mut t = format!("Position {position} of {of}: waiting for the test branch, which another batch is using.");
            if *bisecting {
                t.push_str(" This pull request was in a batch that failed; it is tested again in a smaller one.");
            }
            if let Some(e) = eta {
                t.push_str(&format!(" Estimated time to merge: {}.", span(*e)));
            }
            if *yielded {
                // Mergify's name for it, kept so a reader can look it up.
                report["reason"] = json!("schedule-blocked-ahead-yielded");
                t.push_str(" Its test gave way (schedule-blocked-ahead-yielded): a freeze or a closed merge window holds it back, so pull requests that can merge now were tested first. It stays in the queue and is tested again behind them.");
            }
            ("Waiting for a checks slot".into(), t, None)
        }
        Stage::Testing { batch, attempt, eta, bisecting, tip } => {
            add(&mut labels, &set.queued_label);
            add(&mut labels, &set.checking_label);
            report["batch"] = json!(batch);
            report["attempt"] = json!(attempt);
            report["eta_secs"] = json!(eta);
            report["tip"] = json!(tip);
            let mut t = format!("Testing {} merged on the base branch (attempt {attempt}); tested commit `{}`.", list(batch), tip.chars().take(10).collect::<String>());
            if *bisecting {
                t.push_str(" An earlier batch containing this pull request failed, so this is a smaller one: the queue is looking for the pull request that broke it.");
            }
            if let Some(e) = eta {
                t.push_str(&format!(" About {} left.", span(*e).trim_start_matches("about ")));
            }
            (if *bisecting { "Splitting a failed batch".into() } else { "Running merge queue checks".into() }, t, None)
        }
        Stage::Held(why) => {
            add(&mut labels, &set.queued_label);
            report["held"] = json!(why);
            ("Held in the merge queue".into(), format!("Not tested yet: {why}."), None)
        }
        Stage::Failing(words) => {
            add(&mut labels, &set.queued_label);
            report["failing"] = json!(words);
            ("The merge queue cannot work on this repository".into(), words.clone(), None)
        }
        Stage::Frozen(why) => {
            add(&mut labels, &set.queued_label);
            report["frozen"] = json!(why);
            ("Merging is frozen".into(), format!("Tested, and green, but a freeze holds merging back until it lifts: {why}. It lands then without being tested again."), None)
        }
        Stage::Window(why) => {
            add(&mut labels, &set.queued_label);
            report["window"] = json!(why);
            ("Waiting for the merge schedule".into(), format!("Tested, and green, but its merge window is closed: {why}. It lands when the window opens."), None)
        }
        Stage::Paused(why) => {
            add(&mut labels, &set.queued_label);
            report["paused"] = json!(why);
            ("Merge queue paused".into(), format!("Nothing is tested and nothing lands while the queue is paused: {why}. It keeps its place and goes on when the queue is resumed."), None)
        }
        Stage::Refused { why, tries, wait } => {
            add(&mut labels, &set.queued_label);
            add(&mut labels, &set.checking_label);
            report["refused"] = json!(why);
            report["tries"] = json!(tries);
            ("GitHub refuses to merge".into(), format!("Tested and green, but GitHub refuses to move the base branch: {why}. Asking again {} (refused {tries} times).", if *wait == 0 { "at the next pass".to_string() } else { format!("in {wait}s") }), None)
        }
        Stage::Merged { nothing_landed, batch, combined, squashed } => {
            report["batch"] = json!(batch);
            report["nothing_landed"] = json!(nothing_landed);
            report["combined"] = json!(combined);
            report["squashed"] = json!(squashed);
            if let Some(c) = squashed.as_deref().filter(|_| !*nothing_landed) {
                ("Merged by squash".into(), format!("Landed as commit {c} by squash, together with {}. GitHub shows this pull request as closed, not merged: a squash writes one new commit, so the commits of this pull request are not in the base branch's history. The queue closed it, and the issues it closes.", list(batch)), Some("success"))
            } else if *nothing_landed {
                ("Merged, nothing landed".into(), "The base branch did not change: the content of this pull request was already on it.".into(), Some("success"))
            } else if *combined {
                ("Merged, not tested with the base as it was".into(), format!("Merged by the queue together with {}. This batch passed on the base branch as it was when the batch was built; other batches landed meanwhile and no test ran on the two together (nothing that landed meanwhile shares a scope with this batch, which is all the queue's mode asks).", list(batch)), Some("success"))
            } else {
                ("Merged".into(), format!("Merged by the queue together with {}.", list(batch)), Some("success"))
            }
        }
        Stage::Dequeued { reason, why, evidence } => {
            add(&mut labels, &set.dequeued_label);
            report["reason"] = json!(reason.code());
            report["why"] = json!(why);
            report["evidence"] = json!(evidence);
            let mut t = format!("Taken out of the merge queue ({}): {why}.", reason.code());
            for e in evidence {
                t.push_str(&format!("\n- {e}"));
            }
            if *reason == Reason::PrDequeued {
                t.push_str(&format!("\n\nAdd the `{label}` label to queue it again."));
            } else {
                t.push_str(&format!("\n\nFix it and add the `{label}` label again."));
            }
            let c = if *reason == Reason::ChecksInterrupted { "neutral" } else { "failure" };
            ("Dequeued".into(), t, Some(c))
        }
    };
    let comment = format!("**Merge queue: {title}**\n\n{body}\n\n{REPORT_MARK}{report} -->");
    View { check: Check { title, summary: body, conclusion }, labels, comment, report }
}

/// One line per run of the tested commit that explains why the batch left (`evidence::lines`
/// names the jobs too, where they were read).
pub fn evidence_of(reason: Reason, runs: &[Value]) -> Vec<String> {
    evidence::lines(reason, runs, &BTreeMap::new(), &[])
}

/// Whether a landing left the base branch's files as they were: the merged result holds exactly
/// the files the base had when the batch was built.
pub fn nothing_landed(base_tree: &str, built_tree: &str) -> bool {
    !built_tree.is_empty() && base_tree == built_tree
}

/// The neutral check run on the commit a batch is tested on, naming the pull requests in it.
pub fn batch_check(prs: &[u64]) -> Check {
    Check { title: "Merge queue batch".into(), summary: format!("This commit is the merge of {} on the base branch, tested by the merge queue.", list(prs)), conclusion: Some("neutral") }
}

/// What the queue says of itself on the base branch, in one check run: the pause or the freeze,
/// or that it runs. It costs one write, whatever is queued; each queued pull request is told as
/// well, a few in each pass (`Limits::told`), and the tail of a long queue learns of it only in
/// the passes that follow.
pub fn queue_check(hold: Option<&Hold>) -> Check {
    let neutral = |title: &str, summary: String| Check { title: title.into(), summary, conclusion: Some("neutral") };
    match hold {
        Some(Hold::Paused(w)) => neutral("Merge queue paused", format!("The merge queue is paused: {w}. Nothing is tested or merged until it is resumed (`ci-pool queue resume`). Every queued pull request is told in turn, a few in each pass, front of the queue first.")),
        Some(Hold::Frozen(w)) => neutral("Merge queue frozen", format!("Merging is held back: {w}. Testing goes on.")),
        Some(Hold::Window(w)) => neutral("Merge queue outside its merge window", format!("{w}. Testing goes on; merging waits for the window.")),
        None => Check { title: "Merge queue running".into(), summary: "Nothing pauses or freezes the merge queue now.".into(), conclusion: Some("success") },
    }
}

/// Write the queue's own check run on the base branch when what it says has changed, and only
/// then (`base` is asked for the head commit of the base branch only when there is something to
/// write). Nothing is written for a queue that was never stopped. Returns whether a write was made.
pub fn say_queue(sink: &mut dyn Sink, mem: &mut Memory, hold: Option<&Hold>, base: &mut dyn FnMut() -> Result<String, String>) -> Result<bool, String> {
    let c = queue_check(hold);
    let words = format!("{}|{}", c.title, c.summary);
    let prior = mem.queue_check.clone();
    let wanted = match (&prior, hold) {
        (Some((_, _, w)), _) => *w != words,
        (None, Some(_)) => true,
        (None, None) => false,
    };
    if !wanted {
        return Ok(false);
    }
    let sha = base()?;
    let id = prior.as_ref().filter(|(s, _, _)| *s == sha).map(|(_, id, _)| *id);
    let got = sink.check(0, &sha, id, &c)?;
    mem.queue_check = Some((sha, got.or(id).unwrap_or(0), words));
    Ok(true)
}

/// Whether the comment is to be written for this stage. A comment that already exists is always
/// brought up to date, so it never says something the pull request no longer is.
pub fn comment_wanted(set: &Settings, stage: &Stage, has_comment: bool) -> bool {
    match set.status_comments {
        Comments::None => false,
        Comments::All => true,
        Comments::Outcomes => stage.is_outcome() || has_comment,
    }
}

/// The hidden report of a comment, read back.
pub fn report_of(comment: &str) -> Option<Value> {
    let from = comment.find(REPORT_MARK)? + REPORT_MARK.len();
    let rest = &comment[from..];
    serde_json::from_str(rest[..rest.find(" -->")?].trim()).ok()
}

fn fnv(parts: &[&str]) -> u64 {
    let mut h: u64 = 0xcbf29ce484222325;
    for p in parts {
        for b in p.bytes().chain(std::iter::once(0xff)) {
            h = (h ^ b as u64).wrapping_mul(0x100000001b3);
        }
    }
    h
}

/// What was last written on one pull request.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Applied {
    pub head: String,
    pub check_sig: u64,
    /// (head commit, id) of the check run: a check run belongs to one commit.
    pub check: Option<(String, u64)>,
    pub labels: BTreeSet<String>,
    pub comment_sig: u64,
    pub comment_id: Option<u64>,
    /// The pull request has left (merged or taken out) and this was written for it.
    pub outcome: bool,
    /// An error while writing: nothing is tried again before this time.
    pub retry_at: u64,
    /// A one-pass result (including the reason or merge commit) still owed after a restart.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub owed: Option<Box<Stage>>,
}

/// What the queue remembers between passes and restarts.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Memory {
    pub prs: BTreeMap<u64, Applied>,
    /// Seconds a batch takes from its start to landing, as a moving average.
    #[serde(default)]
    pub avg_run: Option<u64>,
    /// In a batch that failed and was split, until the pull request leaves.
    #[serde(default)]
    pub bisecting: BTreeSet<u64>,
    /// GitHub refused a check run (the token is not an App's): only the commit status is left.
    #[serde(default)]
    pub no_check_runs: bool,
    /// The check run of the commit the batch is tested on: (tip, id).
    #[serde(default)]
    pub batch_check: Option<(String, u64)>,
    /// Every state each pull request went through, with times (`progress`).
    #[serde(default)]
    pub so_far: BTreeMap<u64, Vec<progress::Step>>,
    /// The check run of the queue as a whole on the base branch's head, as last written: (base
    /// commit, check run id, its words).
    #[serde(default)]
    pub queue_check: Option<(String, u64, String)>,
    /// The account the queue writes its comments as, `(login, id)`, from the answer to the first one it wrote (`who`).
    #[serde(default)]
    pub me: Option<(String, u64)>,
}

impl Memory {
    /// A batch took `secs` to land: the average moves a quarter of the way there.
    pub fn took(&mut self, secs: u64) {
        self.avg_run = Some(match self.avg_run {
            None => secs,
            Some(a) => (a * 3 + secs) / 4,
        });
    }
}

/// Where the pieces go. The real one is `gh::surface_io::Io`; tests use a fake.
pub trait Sink {
    /// Create or update the check run of `head`; returns the id to update next time.
    fn check(&mut self, pr: u64, head: &str, prior: Option<u64>, c: &Check) -> Result<Option<u64>, String>;
    fn labels(&mut self, pr: u64, add: &[String], remove: &[String]) -> Result<(), String>;
    /// Create the comment, or edit the one with this id; returns its id. Without an id an
    /// existing comment carrying the report marker is found and edited.
    fn comment(&mut self, pr: u64, id: Option<u64>, body: &str) -> Result<u64, String>;
}

/// Seconds to leave a pull request alone after something could not be written.
const RETRY_SECS: u64 = 60;

/// Whether `apply` would write anything for this pull request: the same three questions, asked
/// without writing. A pass that has used up its writes leaves such a pull request for the next.
pub fn needs_write(set: &Settings, head: &str, v: &View, stage: &Stage, prior: Option<&Applied>, check_runs: bool, now: u64) -> bool {
    let Some(a) = prior else {
        return (check_runs && set.check_run && !head.is_empty()) || !v.labels.is_empty() || comment_wanted(set, stage, false);
    };
    if now < a.retry_at {
        return false;
    }
    let check_sig = fnv(&[head, &v.check.title, &v.check.summary, v.check.conclusion.unwrap_or("")]);
    (check_runs && set.check_run && !head.is_empty() && check_sig != a.check_sig)
        || v.labels != a.labels
        || (comment_wanted(set, stage, a.comment_id.is_some()) && fnv(&[&v.comment]) != a.comment_sig)
}

/// Make GitHub show `v` on pull request `pr` (head commit `head`), writing only what differs from
/// what `prior` says was written. Returns the new record and the errors, one per part that
/// failed; a failed part is tried again after a minute, the others are done.
pub fn apply(sink: &mut dyn Sink, set: &Settings, pr: u64, head: &str, v: &View, stage: &Stage, prior: Option<&Applied>, check_runs: bool, now: u64) -> (Applied, Vec<String>) {
    let mut a = prior.cloned().unwrap_or_default();
    let mut errs = Vec::new();
    if now < a.retry_at {
        return (a, errs);
    }
    a.head = head.to_string();
    let wants_comment = comment_wanted(set, stage, a.comment_id.is_some());
    let check_sig = fnv(&[head, &v.check.title, &v.check.summary, v.check.conclusion.unwrap_or("")]);
    let comment_sig = fnv(&[&v.comment]);
    if check_runs && set.check_run && !head.is_empty() && (check_sig != a.check_sig || prior.is_none()) {
        let same_head = a.check.as_ref().filter(|(h, _)| h == head).map(|(_, id)| *id);
        match sink.check(pr, head, same_head, &v.check) {
            Ok(id) => {
                a.check = id.map(|i| (head.to_string(), i));
                a.check_sig = check_sig;
            }
            Err(e) => errs.push(e),
        }
    }
    let add: Vec<String> = v.labels.difference(&a.labels).cloned().collect();
    let remove: Vec<String> = a.labels.difference(&v.labels).cloned().collect();
    if !add.is_empty() || !remove.is_empty() {
        match sink.labels(pr, &add, &remove) {
            Ok(()) => a.labels = v.labels.clone(),
            Err(e) => errs.push(e),
        }
    }
    if wants_comment && comment_sig != a.comment_sig {
        match sink.comment(pr, a.comment_id, &v.comment) {
            Ok(id) => {
                a.comment_id = Some(id);
                a.comment_sig = comment_sig;
            }
            Err(e) => errs.push(e),
        }
    }
    a.outcome = stage.is_outcome() && errs.is_empty();
    if !errs.is_empty() {
        a.retry_at = now + RETRY_SECS;
    }
    (a, errs)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn build(prs: &[u64], started: u64, tries: u32) -> Build {
        Build { base_sha: "b".into(), tip: "tip1234567890".into(), prs: prs.to_vec(), heads: vec![], started, tree: "t".into(), tries, ..Build::default() }
    }
    struct W {
        ready: Vec<u64>,
        cur: Option<Build>,
        pending: VecDeque<Part>,
        held: BTreeMap<u64, (String, String)>,
        hold: Option<(u8, String)>,
        yielded: BTreeSet<u64>,
        ahead_failed: BTreeSet<u64>,
        refusal: Option<Refusal>,
        bis: BTreeSet<u64>,
        avg: Option<u64>,
    }
    fn world(ready: &[u64]) -> W {
        W { ready: ready.to_vec(), cur: None, pending: VecDeque::new(), held: BTreeMap::new(), hold: None, yielded: BTreeSet::new(), ahead_failed: BTreeSet::new(), refusal: None, bis: BTreeSet::new(), avg: None }
    }
    fn st(w: &W, pr: u64, now: u64) -> Option<Stage> {
        stage(&Snapshot { ready: &w.ready, builds: w.cur.iter().collect(), pending: &w.pending, held: &w.held, failing: None, hold: w.hold.as_ref().map(|(k, w)| match k { 0 => Hold::Paused(w), 1 => Hold::Frozen(w), _ => Hold::Window(w) }), yielded: &w.yielded, ahead_failed: &w.ahead_failed, refusal: w.refusal.as_ref(), bisecting: &w.bis, avg_run: w.avg, batch_max: 2, now }, pr)
    }
    #[test]
    fn a_member_of_the_batch_shows_that_the_queue_cannot_work_once_it_is_told() {
        let mut w = world(&[1]);
        w.cur = Some(Build { base_sha: "b".into(), tip: "t".into(), prs: vec![1], heads: vec![], started: 0, ..Build::default() });
        let snap = |failing| stage(&Snapshot { ready: &w.ready, builds: w.cur.iter().collect(), pending: &w.pending, held: &w.held, failing, hold: None, yielded: &w.yielded, ahead_failed: &w.ahead_failed, refusal: None, bisecting: &w.bis, avg_run: None, batch_max: 2, now: 5 }, 1);
        assert!(matches!(snap(None), Some(Stage::Testing { .. })));
        assert_eq!(snap(Some("words")), Some(Stage::Failing("words".into())));
    }

    fn set() -> Settings {
        Settings { checking_label: "checking".into(), ..Settings::default() }
    }

    #[test]
    fn a_queued_pull_request_gets_a_position_and_an_estimate() {
        let mut w = world(&[1, 2, 3, 4, 5]);
        w.cur = Some(build(&[1, 2], 100, 0));
        w.avg = Some(600);
        // #3 and #4 are the next batch (batch_max 2): one batch under test plus its own.
        assert_eq!(st(&w, 3, 220), Some(Stage::Queued { position: 3, of: 5, eta: Some(2 * 600 - 120) }));
        assert_eq!(st(&w, 5, 220), Some(Stage::Queued { position: 5, of: 5, eta: Some(3 * 600 - 120) }));
        assert_eq!(st(&w, 9, 220), None);
        let v = view(&set(), "ready-to-merge", 3, &st(&w, 3, 220).unwrap());
        assert_eq!(v.check.title, "In merge queue");
        assert_eq!(v.check.conclusion, None);
        assert!(v.check.summary.contains("Position 3 of 5"), "{}", v.check.summary);
        assert!(v.check.summary.contains("Estimated time to merge: about 18 min"), "{}", v.check.summary);
        assert_eq!(v.labels, BTreeSet::from(["queued".to_string()]));
        assert_eq!((v.report["state"].as_str(), v.report["position"].as_u64(), v.report["eta_secs"].as_u64()), (Some("queued"), Some(3), Some(1080)));
    }

    #[test]
    fn without_a_history_there_is_a_position_and_no_estimate() {
        let w = world(&[7]);
        let s = st(&w, 7, 0).unwrap();
        assert_eq!(s, Stage::Queued { position: 1, of: 1, eta: None });
        let v = view(&set(), "ready-to-merge", 7, &s);
        assert!(!v.check.summary.contains("Estimated"));
        assert!(v.report["eta_secs"].is_null());
    }

    #[test]
    fn a_pull_request_in_the_batch_under_test_is_testing_with_the_checking_label() {
        let mut w = world(&[1, 2, 3]);
        w.cur = Some(build(&[1, 2], 0, 1));
        w.avg = Some(300);
        let s = st(&w, 2, 100).unwrap();
        assert_eq!(s, Stage::Testing { batch: vec![1, 2], attempt: 2, eta: Some(200), bisecting: false, tip: "tip1234567890".into() });
        let v = view(&set(), "ready-to-merge", 2, &s);
        assert_eq!(v.check.title, "Running merge queue checks");
        assert!(v.check.summary.contains("#1, #2") && v.check.summary.contains("attempt 2") && v.check.summary.contains("tip1234567"));
        assert_eq!(v.labels, BTreeSet::from(["queued".to_string(), "checking".to_string()]));
        // The checking label is off by default.
        assert_eq!(view(&Settings::default(), "ready-to-merge", 2, &s).labels, BTreeSet::from(["queued".to_string()]));
    }

    #[test]
    fn a_split_batch_says_so_and_keeps_the_checking_label_while_it_waits() {
        let mut w = world(&[1, 2, 3, 4]);
        w.cur = Some(build(&[1, 2], 0, 0));
        w.pending = VecDeque::from([Part::of(vec![3, 4])]);
        w.bis = BTreeSet::from([1, 2, 3, 4]);
        let t = view(&set(), "ready-to-merge", 1, &st(&w, 1, 0).unwrap());
        assert_eq!(t.check.title, "Splitting a failed batch");
        assert_eq!(t.report["state"], "bisecting");
        let s = st(&w, 4, 0).unwrap();
        assert!(matches!(s, Stage::Slot { position: 4, of: 4, bisecting: true, .. }), "{s:?}");
        let v = view(&set(), "ready-to-merge", 4, &s);
        assert_eq!(v.check.title, "Waiting for a checks slot");
        assert_eq!(v.report["state"], "waiting-for-slot");
        assert!(v.labels.contains("checking") && v.labels.contains("queued"));
    }

    #[test]
    fn a_pull_request_stopped_by_the_batch_under_it_says_so_under_the_name_mergify_gives_it() {
        let mut w = world(&[1, 2]);
        w.ahead_failed = BTreeSet::from([2]);
        let s = st(&w, 2, 0).unwrap();
        assert!(matches!(s, Stage::BehindFailed { position: 2, of: 2, .. }), "{s:?}");
        let v = view(&set(), "ready-to-merge", 2, &s);
        assert_eq!((v.report["state"].as_str(), v.report["reason"].as_str()), (Some("queued"), Some("batch-ahead-failed")));
        assert!(v.check.summary.contains("a batch ahead of it failed"), "{}", v.check.summary);
        let plain = view(&set(), "ready-to-merge", 1, &st(&w, 1, 0).unwrap());
        assert!(plain.report["reason"].is_null());
    }

    #[test]
    fn a_pull_request_whose_test_gave_way_says_so_under_the_name_mergify_gives_it() {
        let mut w = world(&[1, 2]);
        w.cur = Some(build(&[2], 0, 0));
        w.pending = VecDeque::from([Part::of(vec![1])]);
        w.yielded = BTreeSet::from([1]);
        let s = st(&w, 1, 0).unwrap();
        assert!(matches!(s, Stage::Slot { position: 2, of: 2, yielded: true, .. }), "{s:?}");
        let v = view(&set(), "ready-to-merge", 1, &s);
        assert_eq!((v.check.title.as_str(), v.report["state"].as_str(), v.report["reason"].as_str()), ("Waiting for a checks slot", Some("waiting-for-slot"), Some("schedule-blocked-ahead-yielded")));
        assert!(v.check.summary.contains("gave way") && v.check.summary.contains("stays in the queue"), "{}", v.check.summary);
        // One that waits for its turn without having given way says nothing of the kind.
        w.yielded.clear();
        let plain = view(&set(), "ready-to-merge", 1, &st(&w, 1, 0).unwrap());
        assert!(plain.report["reason"].is_null() && !plain.check.summary.contains("gave way"));
    }

    #[test]
    fn held_frozen_and_refused_say_what_they_wait_for() {
        let mut w = world(&[1, 2]);
        w.held.insert(1, ("h".into(), "review required".into()));
        let h = view(&set(), "ready-to-merge", 1, &st(&w, 1, 0).unwrap());
        assert_eq!((h.check.title.as_str(), h.check.conclusion), ("Held in the merge queue", None));
        assert!(h.check.summary.contains("review required"));
        // The held one does not count in the position of the others.
        assert_eq!(st(&w, 2, 0), Some(Stage::Queued { position: 1, of: 1, eta: None }));
        // A freeze touches the batch that waits for it, not the pull requests queued behind.
        w.hold = Some((1, "frozen by #9".into()));
        assert_eq!(st(&w, 2, 0), Some(Stage::Queued { position: 1, of: 1, eta: None }));
        w.cur = Some(build(&[2], 0, 0));
        let f = view(&set(), "ready-to-merge", 2, &st(&w, 2, 0).unwrap());
        assert_eq!(f.check.title, "Merging is frozen");
        assert!(f.check.summary.contains("frozen by #9") && f.check.summary.contains("without being tested again"));
        assert_eq!(f.report["state"], "frozen");
        w.hold = Some((2, "waiting_schedule: opens 2026-12-21T08:00:00Z".into()));
        let wnd = view(&set(), "ready-to-merge", 2, &st(&w, 2, 0).unwrap());
        assert_eq!((wnd.check.title.as_str(), wnd.report["state"].as_str()), ("Waiting for the merge schedule", Some("waiting_schedule")));
        assert!(wnd.check.summary.contains("2026-12-21T08:00:00Z") && wnd.labels.contains("queued"));
        w.cur = None;
        let mut w = world(&[1]);
        w.cur = Some(build(&[1], 0, 0));
        w.hold = None;
        w.refusal = Some(Refusal { why: "protected branch".into(), tries: 2, until: 130 });
        let r = view(&set(), "ready-to-merge", 1, &st(&w, 1, 100).unwrap());
        assert_eq!(r.check.title, "GitHub refuses to merge");
        assert!(r.check.summary.contains("protected branch") && r.check.summary.contains("30s"));
    }

    #[test]
    fn a_merged_pull_request_has_no_state_label_and_says_when_nothing_landed() {
        let m = view(&set(), "ready-to-merge", 1, &Stage::Merged { nothing_landed: false, batch: vec![1, 2], combined: false, squashed: None });
        assert_eq!((m.check.title.as_str(), m.check.conclusion), ("Merged", Some("success")));
        assert!(m.labels.is_empty());
        assert!(m.check.summary.contains("#1, #2"));
        let c = view(&set(), "ready-to-merge", 1, &Stage::Merged { nothing_landed: false, batch: vec![1, 2], combined: true, squashed: None });
        assert_eq!(c.check.title, "Merged, not tested with the base as it was");
        assert!(c.comment.contains("no test ran on the two together"), "{}", c.comment);
        let n = view(&set(), "ready-to-merge", 1, &Stage::Merged { nothing_landed: true, batch: vec![1], combined: false, squashed: None });
        assert_eq!(n.check.title, "Merged, nothing landed");
        assert!(n.comment.contains("already on it"));
        assert_eq!(n.report["nothing_landed"], true);
    }

    #[test]
    fn a_squashed_pull_request_says_which_commit_it_landed_as_and_why_github_shows_it_closed() {
        let landed = [(1, "h1b".to_string(), "c2".to_string()), (1, "h1".to_string(), "c1".to_string())];
        let s = left(&landed, 1, "h1", "gone");
        assert_eq!(s, Stage::Merged { nothing_landed: false, batch: vec![1], combined: false, squashed: Some("c1".into()) });
        let v = view(&set(), "ready-to-merge", 1, &s);
        assert_eq!((v.check.title.as_str(), v.check.conclusion), ("Merged by squash", Some("success")));
        assert!(v.comment.contains("Landed as commit c1 by squash") && v.comment.contains("closed, not merged"), "{}", v.comment);
        assert_eq!(v.report["squashed"], "c1");
        assert_eq!(squash_of(&landed, 1, None).as_deref(), Some("c2"), "the latest");
        assert!(matches!(left(&landed, 1, "h9", "gone"), Stage::Dequeued { reason: Reason::PrDequeued, .. }));
    }

    #[test]
    fn a_dequeued_pull_request_has_the_label_a_code_and_the_runs_that_explain_it() {
        let s = Stage::Dequeued { reason: Reason::CiFailed, why: "CI failed on the merged result".into(), evidence: vec!["[build](https://x/1): failure".into()] };
        let v = view(&set(), "ready-to-merge", 4, &s);
        assert_eq!((v.check.title.as_str(), v.check.conclusion), ("Dequeued", Some("failure")));
        assert_eq!(v.labels, BTreeSet::from(["dequeued".to_string()]));
        assert!(v.comment.contains("(ci-failed)") && v.comment.contains("- [build](https://x/1): failure") && v.comment.contains("add the `ready-to-merge` label again"));
        assert_eq!(v.report["reason"], "ci-failed");
        assert_eq!(v.report["evidence"][0], "[build](https://x/1): failure");
        // An interruption is neutral, not a failure.
        let i = view(&set(), "ready-to-merge", 4, &Stage::Dequeued { reason: Reason::ChecksInterrupted, why: "x".into(), evidence: vec![] });
        assert_eq!(i.check.conclusion, Some("neutral"));
        // Taken out by a person: the way back is the label.
        let p = view(&set(), "ready-to-merge", 4, &Stage::Dequeued { reason: Reason::PrDequeued, why: "no longer labelled".into(), evidence: vec![] });
        assert!(p.comment.contains("to queue it again"));
    }

    #[test]
    fn the_words_of_the_queue_become_codes() {
        let c = Reason::classify;
        assert_eq!(c("CI failed on the merged result"), Reason::CiFailed);
        assert_eq!(c("CI already failed on exactly this content"), Reason::CiFailed);
        assert_eq!(c("CI did not finish in time on the merged result"), Reason::ChecksTimeout);
        assert_eq!(c("no workflow ran on the merge-queue test branch"), Reason::NoCi);
        assert_eq!(c("CI was cancelled on the merged result, and running it again did not help"), Reason::ChecksInterrupted);
        assert_eq!(c("merge conflict with the base branch"), Reason::MergeConflict);
        assert_eq!(c("gave up splitting the failed batch: too many attempts"), Reason::BisectionCap);
        assert_eq!(c("CI failed on the merged result, and splitting it again would use more attempts than the 2 allowed (batch_max_failure_resolution_attempts)"), Reason::BisectionCap);
        assert_eq!(c("dropped by bisection elimination: the last round of splitting a failed batch had no check left to test it"), Reason::BisectionElimination);
        assert_eq!(c("stack-predecessor-dequeued: #4 below it in its stack left the queue (merge conflict with the base branch)"), Reason::StackPredecessorDequeued);
        assert_eq!(c("something new"), Reason::Other);
        assert!(Reason::CiFailed.is_ci() && !Reason::MergeConflict.is_ci());
        let codes: BTreeSet<_> = [Reason::CiFailed, Reason::ChecksTimeout, Reason::NoCi, Reason::ChecksInterrupted, Reason::MergeConflict, Reason::PrDequeued, Reason::BisectionCap, Reason::StackPredecessorDequeued, Reason::Other].iter().map(|r| r.code()).collect();
        assert_eq!(codes.len(), 9);
    }

    #[test]
    fn the_report_in_the_comment_reads_back() {
        let s = Stage::Dequeued { reason: Reason::NoCi, why: "no workflow ran".into(), evidence: vec![] };
        let v = view(&set(), "ready-to-merge", 4, &s);
        assert_eq!(report_of(&v.comment), Some(v.report.clone()));
        assert_eq!(report_of("no report here"), None);
    }

    #[test]
    fn a_landing_that_changed_no_file_is_told_apart_and_a_batch_is_named_on_its_commit() {
        assert!(nothing_landed("t1", "t1"));
        assert!(!nothing_landed("t1", "t2"));
        assert!(!nothing_landed("", ""), "an unknown tree says nothing");
        let c = batch_check(&[3, 5]);
        assert_eq!((c.conclusion, c.summary.contains("#3, #5")), (Some("neutral"), true));
    }

    fn runs() -> Vec<Value> {
        vec![
            json!({"name": "build", "status": "completed", "conclusion": "failure", "html_url": "https://x/1"}),
            json!({"name": "lint", "status": "completed", "conclusion": "success"}),
            json!({"name": "slow", "status": "in_progress", "conclusion": null, "html_url": "https://x/3"}),
            json!({"name": "mac", "status": "completed", "conclusion": "cancelled"}),
        ]
    }

    #[test]
    fn the_runs_that_explain_each_reason_are_named() {
        assert_eq!(evidence_of(Reason::CiFailed, &runs()), vec!["[build](https://x/1): failure".to_string()]);
        assert_eq!(evidence_of(Reason::ChecksTimeout, &runs()), vec!["[slow](https://x/3): still running when the time ran out".to_string()]);
        assert_eq!(evidence_of(Reason::ChecksInterrupted, &runs()), vec!["mac: cancelled without an answer".to_string()]);
        assert!(evidence_of(Reason::NoCi, &[])[0].contains("push"));
        assert!(evidence_of(Reason::ChecksTimeout, &runs()[..2])[0].contains("did not report"));
        assert!(evidence_of(Reason::MergeConflict, &runs()).is_empty());
    }

    #[test]
    fn the_estimate_is_a_moving_average_of_batch_times() {
        let mut m = Memory::default();
        m.took(400);
        assert_eq!(m.avg_run, Some(400));
        m.took(800);
        assert_eq!(m.avg_run, Some(500));
        assert!(span(30).contains("less than") && span(600) == "about 10 min" && span(7200) == "about 2.0 h");
    }

    #[test]
    fn status_comments_decide_which_stages_get_a_comment() {
        let q = Stage::Queued { position: 1, of: 1, eta: None };
        let m = Stage::Merged { nothing_landed: false, batch: vec![1], combined: false, squashed: None };
        let mut s = Settings::default();
        assert!(comment_wanted(&s, &q, false) && comment_wanted(&s, &m, false));
        s.status_comments = Comments::Outcomes;
        assert!(!comment_wanted(&s, &q, false) && comment_wanted(&s, &m, false));
        // A comment that exists is kept true.
        assert!(comment_wanted(&s, &q, true));
        s.status_comments = Comments::None;
        assert!(!comment_wanted(&s, &m, true));
    }

    #[derive(Default)]
    struct Fake {
        checks: Vec<(u64, String, Option<u64>)>,
        labels: Vec<(u64, Vec<String>, Vec<String>)>,
        comments: Vec<(u64, Option<u64>)>,
        fail: bool,
    }
    impl Sink for Fake {
        fn check(&mut self, pr: u64, head: &str, prior: Option<u64>, _: &Check) -> Result<Option<u64>, String> {
            if self.fail {
                return Err("denied".into());
            }
            self.checks.push((pr, head.into(), prior));
            Ok(Some(prior.unwrap_or(77)))
        }
        fn labels(&mut self, pr: u64, add: &[String], remove: &[String]) -> Result<(), String> {
            self.labels.push((pr, add.to_vec(), remove.to_vec()));
            Ok(())
        }
        fn comment(&mut self, pr: u64, id: Option<u64>, _: &str) -> Result<u64, String> {
            self.comments.push((pr, id));
            Ok(id.unwrap_or(500))
        }
    }

    fn put(f: &mut Fake, prior: Option<&Applied>, head: &str, s: &Stage, now: u64) -> (Applied, Vec<String>) {
        let v = view(&set(), "ready-to-merge", 1, s);
        apply(f, &set(), 1, head, &v, s, prior, true, now)
    }

    #[test]
    fn nothing_is_called_when_nothing_changed_and_one_comment_is_edited_in_place() {
        let mut f = Fake::default();
        let q1 = Stage::Queued { position: 2, of: 3, eta: None };
        let (a, e) = put(&mut f, None, "h1", &q1, 0);
        assert!(e.is_empty());
        assert_eq!((f.checks.len(), f.labels.len(), f.comments.len()), (1, 1, 1));
        assert_eq!(f.labels[0], (1, vec!["queued".to_string()], vec![]));
        // The same view again: no call at all.
        let (a2, _) = put(&mut f, Some(&a), "h1", &q1, 10);
        assert_eq!(a2, a);
        assert_eq!((f.checks.len(), f.labels.len(), f.comments.len()), (1, 1, 1));
        // Position moves: the check and the comment are updated, the labels are not touched.
        let q2 = Stage::Queued { position: 1, of: 3, eta: None };
        let (a3, _) = put(&mut f, Some(&a2), "h1", &q2, 20);
        assert_eq!((f.checks.len(), f.labels.len(), f.comments.len()), (2, 1, 2));
        assert_eq!(f.checks[1].2, Some(77), "the check run is updated, not created again");
        assert_eq!(f.comments[1], (1, Some(500)), "the comment is edited, not posted again");
        // Out of the queue: the state label is swapped for the dequeued one, same comment.
        let d = Stage::Dequeued { reason: Reason::CiFailed, why: "CI failed".into(), evidence: vec![] };
        let (a4, _) = put(&mut f, Some(&a3), "h1", &d, 30);
        assert_eq!(f.labels[1], (1, vec!["dequeued".to_string()], vec!["queued".to_string()]));
        assert_eq!(f.comments[2], (1, Some(500)));
        assert!(a4.outcome);
        // Queued again: back to the queued label, still the same comment.
        let (a5, _) = put(&mut f, Some(&a4), "h1", &q1, 40);
        assert_eq!(f.labels[2], (1, vec!["queued".to_string()], vec!["dequeued".to_string()]));
        assert_eq!(f.comments[3], (1, Some(500)));
        assert!(!a5.outcome);
    }

    #[test]
    fn a_new_commit_gets_a_new_check_run_but_the_same_comment() {
        let mut f = Fake::default();
        let q = Stage::Queued { position: 1, of: 1, eta: None };
        let (a, _) = put(&mut f, None, "h1", &q, 0);
        let (_, _) = put(&mut f, Some(&a), "h2", &q, 10);
        assert_eq!(f.checks.len(), 2);
        assert_eq!(f.checks[1], (1, "h2".into(), None));
        assert_eq!(f.comments.len(), 1, "the comment text did not change");
    }

    #[test]
    fn a_failed_write_is_tried_again_after_a_minute_and_the_other_parts_still_go() {
        let mut f = Fake { fail: true, ..Fake::default() };
        let q = Stage::Queued { position: 1, of: 1, eta: None };
        let (a, e) = put(&mut f, None, "h1", &q, 100);
        assert_eq!(e, vec!["denied".to_string()]);
        assert_eq!((f.labels.len(), f.comments.len()), (1, 1));
        assert_eq!(a.retry_at, 160);
        f.fail = false;
        let (a2, _) = put(&mut f, Some(&a), "h1", &q, 120);
        assert_eq!(a2, a, "nothing before the retry time");
        assert!(f.checks.is_empty());
        let (_, e) = put(&mut f, Some(&a), "h1", &q, 160);
        assert!(e.is_empty());
        assert_eq!(f.checks.len(), 1);
        assert_eq!(f.labels.len(), 1, "the labels were done the first time");
    }

    #[test]
    fn with_comments_off_or_check_runs_refused_only_labels_are_written() {
        let q = Stage::Queued { position: 1, of: 1, eta: None };
        let mut s = Settings::default();
        s.status_comments = Comments::None;
        let mut f = Fake::default();
        let v = view(&s, "ready-to-merge", 1, &q);
        apply(&mut f, &s, 1, "h", &v, &q, None, false, 0);
        assert_eq!((f.checks.len(), f.labels.len(), f.comments.len()), (0, 1, 0));
    }

    #[test]
    fn labels_that_are_not_configured_are_not_written() {
        let s = Settings { queued_label: String::new(), dequeued_label: String::new(), ..Settings::default() };
        let v = view(&s, "ready-to-merge", 1, &Stage::Queued { position: 1, of: 1, eta: None });
        assert!(v.labels.is_empty());
    }

    #[test]
    fn a_pause_is_said_once_on_the_base_branch_whatever_is_queued_and_its_end_is_said_too() {
        let (mut f, mut m) = (Fake::default(), Memory::default());
        let asked = std::cell::Cell::new(0);
        let mut base = || {
            asked.set(asked.get() + 1);
            Ok("b1".to_string())
        };
        // Never stopped: nothing is written and the base is not asked for.
        assert_eq!(say_queue(&mut f, &mut m, None, &mut base), Ok(false));
        let hold = Hold::Paused("CI incident");
        assert_eq!(say_queue(&mut f, &mut m, Some(&hold), &mut base), Ok(true));
        assert_eq!(f.checks, vec![(0, "b1".to_string(), None)]);
        // Passes after it, the same words: nothing, and no question about the base.
        for _ in 0..50 {
            assert_eq!(say_queue(&mut f, &mut m, Some(&hold), &mut base), Ok(false));
        }
        assert_eq!((f.checks.len(), asked.get()), (1, 1));
        // The reason changes: the same check run is edited. Resumed: it says the queue runs.
        assert_eq!(say_queue(&mut f, &mut m, Some(&Hold::Paused("deploy")), &mut base), Ok(true));
        assert_eq!(f.checks[1], (0, "b1".to_string(), Some(77)));
        assert_eq!(say_queue(&mut f, &mut m, None, &mut base), Ok(true));
        assert_eq!(say_queue(&mut f, &mut m, None, &mut base), Ok(false));
        assert!(queue_check(None).conclusion == Some("success") && queue_check(Some(&hold)).summary.contains("CI incident"));
        // A refused write is an error and leaves what was known as it was, so the next pass tries again.
        let (mut f, mut m) = (Fake { fail: true, ..Fake::default() }, Memory::default());
        assert!(say_queue(&mut f, &mut m, Some(&hold), &mut base).is_err() && m.queue_check.is_none());
    }
}
