//! The queue itself, with no network in it: which pull requests to batch, what to do with a
//! verdict, how to find the one that broke a batch. Design after rust-lang/bors (ideas only).
//!
//! `step()` below is the list of phases; each lives in the file that names its concern:
//! `gate` (what may enter or stay), `fill` (whether another batch may start, and which), `order`
//! (priority: who is taken first, who may stop a test), `stack` (stacked pull requests: who waits for
//! whom, what leaves with one), `batch` (choosing and building a batch), `verdict` (reading CI's
//! answer), `split` (cutting or ejecting a failed batch), `land` (moving the base branch, refusals and
//! back-off), `freeze` (a pause, a freeze, a closed merge window: what each stops), `rules` (what a
//! person has said about that, and when a pull request may land), `stale` (what reached the base since
//! a batch was built on it), `inference` (what a split may conclude about the pull request it set
//! aside). The rest are pure functions over numbers: `sizing` (how big a batch is), `shape` (what a
//! pull request touches, grouping, capacities), `speculate` (which batch is built on which, and which
//! one lands or is resolved next), `failfirst` (judging a part of a split by the checks that failed).
use serde::{Deserialize, Serialize};
use crate::depends::{Dep, Found};
use crate::priority::{self, Attrs};
pub use crate::stacks::Move;
use crate::stacks::Stacks;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque};
pub use backoff::Backoff;

mod backoff;
mod batch;
mod build;
mod did;
mod pr;
mod records;
pub mod failfirst;
mod fill;
mod telling;
pub use telling::{about, backoff, begin as begin_tellings, About, cannot_write, in_turn, may_try, turn, Refused, Round, WriteBlock, Wrote, GIVEN_UP_WAIT, REFUSED_MAX, TELL_GIVE_UP, TELL_STEP_MAX};
pub mod facts;
pub mod failing;
mod freeze;
pub mod doubt;
pub mod gate;
pub mod inference;
mod guard;
mod land;
mod plan;
mod recover;
pub mod refuse;
pub mod order;
pub mod owe;
mod rebase;
pub mod rules;
pub mod shape;
pub mod sizing;
pub mod speculate;
pub mod split;
mod stuck;
pub mod stack;
pub mod stale;
mod verdict;
mod unread;
pub use telling::{drop_unheld, tell_held};
pub use telling::tell;
pub use unread::{UNREAD_LEAVES_MAX, needs as unread_needs, prune_unread, UnreadPending, UNREAD_NEED_SECS};

pub use build::{Build, Part};
pub use did::{Did, Limits};
pub use pr::{Labelled, Pr, PrState, Verdict};
pub use records::{Owed, Probed, Refusal, Waiting};
pub use queue_settings::{fold, same_label};
pub use doubt::Doubt;
pub use inference::Inference;
pub use stuck::Stuck;
pub use land::{members_from_message, members_line, LandRef, MoveToken, Prepared};
pub use refuse::NoMerge;
pub use shape::Shape;
pub use sizing::Recent;
pub use stale::BaseMove;
pub use plan::Plan;
pub use rules::{Facts, Rules, Stop, Stops};
pub use freeze::{push_held_now, pushes_held, Stopping};
pub use order::ready_on;
pub use owe::Closing;
pub use rebase::{Rebase, Unrebased, REBASE_BACKOFF, REBASE_TRIES};
#[cfg(test)]
pub(crate) use batch::{PICK_LOOK, PICK_ROTATE};
mod hub;
pub use hub::{Hold, Hub, Layout, Retarget};


/// How many verdicts to remember per repository.
const KNOWN_MAX: usize = 256;

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct State {
    /// The batch CI is looking at: the first of those under test (see `spec`).
    pub cur: Option<Build>,
    /// Ejections from a failed batch still awaiting a write slot, keyed by PR and checked against its head.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub expulsions: BTreeMap<u64, (String, String)>,
    /// The batches tested at the same time as `cur`, each built on top of one ahead of it (or on
    /// the base), in the order they were started. Empty while one batch is tested at a time.
    #[serde(default)]
    pub spec: Vec<Build>,
    /// Parts of a failed batch still to be tested, front first.
    pub pending: VecDeque<Part>,
    /// What each split that set a pull request aside may conclude about it, and what that rests on
    /// (`Inference`); the pull requests set aside are tested again in a new batch once it is over.
    #[serde(default)]
    pub splits: Vec<Inference>,
    /// The commit each pull request had that a last round of a split left untested (`Build::drop_after`): they are
    /// taken out when the batch is resolved, and only if they still have it then (`inference::still_at`).
    #[serde(default)]
    pub dropped: BTreeMap<u64, String>,
    /// What the queue itself moved the base branch by, newest last: what reached the base is worked out
    /// from these and the base (`stale`). Kept as far back as a batch in flight was built on.
    #[serde(default)]
    pub moves: VecDeque<BaseMove>,
    /// A landing by merge whose commit is made and whose move of the base is still to come (`land::settle`).
    #[serde(default)]
    pub prepared: Option<Prepared>,
    /// Landings by merge that no test has seen, and what is done about a base that may be red because of them (`doubt`).
    /// A state of the version before kept a list of numbers under this key (the stack members whose loss of the label
    /// was not yet confirmed, now `stack_doubt`): it is read as nothing, since a member is taken out only when the next
    /// step's read agrees and the list is asked for again.
    #[serde(default, deserialize_with = "doubt::read_key")]
    pub doubt: Doubt,
    /// When the batch being filled got its first pull request (see `batch_max_wait_secs`).
    #[serde(default)]
    pub forming: Option<u64>,
    /// How the last batches cut from the queue ended, to size the next one.
    #[serde(default)]
    pub recent: Recent,
    /// Verdicts CI gave on the test branch, by tree: (tree, green). The workflow files are part
    /// of the tree, so the same tree means the same files under the same checks.
    #[serde(default)]
    pub known: VecDeque<(String, bool)>,
    /// The commit whose test proved each green tree in `known`: `[queue.land]` checks of a landing
    /// without a test of its own are judged on it (tree, commit).
    #[serde(default)]
    pub proofs: VecDeque<(String, String)>,
    /// What each held pull request was last told, as (head commit, reason): the words are written on
    /// the head commit, so a new commit needs them again even when the reason is the same.
    #[serde(default)]
    pub shown: BTreeMap<u64, (String, String)>,
    /// GitHub refused to move the base branch for a reason other than "it moved": nothing tries
    /// again before `until`.
    #[serde(default)]
    pub refusal: Option<Refusal>,
    /// The head each pull request had when the queue last put its label on it by itself
    /// (auto-queue). One whose label is gone while the head is the same was left out by the queue
    /// or by a person: it is not labelled again until it gets a new commit.
    #[serde(default)]
    pub auto_labelled: BTreeMap<u64, String>,
    /// What the merge protections last wrote for each pull request, kept so a restart writes
    /// nothing again for what has not changed.
    #[serde(default)]
    pub written: BTreeMap<u64, Written>,
    /// The newest change of any pull request the protections have looked at: the next look reads
    /// the listing sorted by update time only down to here.
    #[serde(default)]
    pub looked_until: String,
    /// Pull requests auto-queue is waiting on only for something that comes by itself (a check
    /// running): looked at again every pass, with the head they had.
    #[serde(default)]
    pub auto_watch: BTreeMap<u64, String>,
    /// Pull requests the protections have not looked at yet (the first look at thousands of open
    /// pull requests is spread over passes), by number.
    #[serde(default)]
    pub backlog: std::collections::BTreeSet<u64>,
    /// The pull requests that carried the label at the last pass: one that is gone from the
    /// labelled ones and is closed or merged is forgotten.
    #[serde(default)]
    pub last_labelled: std::collections::BTreeSet<u64>,
    /// What the protections could not write for a pull request, and when to try again.
    #[serde(default)]
    pub failed: BTreeMap<u64, Failed>,
    /// When each pull request was last seen by the protections: what is not seen for long is
    /// forgotten first when the memory is cut down.
    #[serde(default)]
    pub seen: BTreeMap<u64, u64>,
    /// When a member of a batch was first found waiting for something at the gate (a check that
    /// has not reported on the tested commit), so the wait is bounded from there.
    #[serde(default)]
    pub wait_since: BTreeMap<u64, u64>,
    /// The time up to which this queue has accounted for what it could look at: set to `now` by a
    /// step that looked well, and by the start of a step that follows one that did not (see
    /// `mind_the_blind`). Persisted, so a restart knows when the process went down.
    #[serde(default)]
    pub seen_at: Option<u64>,
    /// A step of this pass ended without an error and GitHub's rate limit did not hold it back.
    /// Only a step that completed well sets it; `begin_pass` takes it at the start of every pass,
    /// so a pass that never reaches a step (a whole-pass hold, a failed read of the list, a panic,
    /// a restart) leaves it false without having to remember to. Kept in memory only.
    #[serde(skip)]
    pub looked: InMemory,
    /// What `looked` was when this pass began: the look before this one was good.
    #[serde(skip)]
    pub prior: InMemory,
    /// Steps that were tried and failed, in a run (see `failing.rs`); saved.
    #[serde(default)]
    pub failing: Option<failing::Failing>,
    /// Which repository this state is of: GitHub's node id and creation time, so that a repository
    /// that later takes the same name does not find this one's batch, told set or numbers.
    #[serde(default)]
    pub repo_id: Option<String>,
    /// Tellings that were refused, with their waits (see `telling.rs`); saved.
    #[serde(default)]
    pub tell_refused: BTreeMap<String, Refused>,
    /// The repository cannot be written to: no telling before its `until`; saved.
    #[serde(default)]
    pub write_block: Option<WriteBlock>,
    /// Tellings given up after `TELL_GIVE_UP` tries; saved.
    #[serde(default)]
    pub tell_gave_up: u64,
    /// A hold on tellings lifted and what it kept back is being told, `TELL_STEP_MAX` a step; saved, so
    /// that a restart in the middle keeps the spread.
    #[serde(default)]
    pub draining: bool,
    /// Tellings refused for their own reason above `REFUSED_MAX`: key and the time of the last try.
    #[serde(default)]
    pub overflow: BTreeMap<String, Refused>,
    /// Different pull requests in a row with the same doubtful refusal (403, 404).
    #[serde(default)]
    pub streak: telling::Streak,
    /// When each pull request was first wanted told (not saved): the newest are told first.
    #[serde(skip)]
    pub first_wanted: BTreeMap<u64, u64>,
    /// What the step in progress knows of tellings (not saved).
    #[serde(skip)]
    pub telling: telling::Round,
    /// The time of the step in progress (set by `step`; not saved).
    #[serde(skip)]
    pub at: Clock,
    /// This pass tried a step and it failed; kept in memory only.
    #[serde(skip)]
    pub tried: InMemory,
    /// The pass before this one tried a step and it failed.
    #[serde(skip)]
    pub chained: InMemory,
    /// Pull requests that left a batch for something that could not be read: they do not enter
    /// another batch before it has been read once.
    #[serde(default)]
    pub unread_pending: BTreeMap<u64, UnreadPending>,
    /// How often each pull request (at a head) left a batch for something that could not be read:
    /// the `UNREAD_LEAVES_MAX`th time it leaves the queue.
    #[serde(default)]
    pub unread_left: BTreeMap<u64, (String, u32)>,
    /// Pull requests the last builds could not rebase (`Hub::rebased`), by number: kept only while
    /// each is queued at the head that was refused, so a new commit or leaving starts it again.
    #[serde(default)]
    pub unrebased: BTreeMap<u64, Unrebased>,
    /// What landings left the queue to do (`owe`): the pull requests it closes itself, written before
    /// the base moves, dropped once done. At most `owe::OWED_MAX`.
    #[serde(default)]
    pub closing: Vec<Closing>,
    /// What the queue landed and closed itself (`owe`), oldest first: (pull request, the head it
    /// was built from, the commit it landed as). One labelled again at that head does not land
    /// again (`owe::not_landed`), and a pull request that left the queue shows where it landed. The
    /// newest `owe::LANDED_MAX`.
    #[serde(default)]
    pub landed: VecDeque<(u64, String, String)>,
    /// Pull requests whose test was stopped to let ones that can land now go first, until they
    /// are tested again.
    #[serde(default)]
    pub yielded: BTreeSet<u64>,
    /// Pull requests whose test was stopped because a batch under theirs failed, until they are
    /// tested again (`batch-ahead-failed`).
    #[serde(default)]
    pub ahead_failed: BTreeSet<u64>,
    /// Pull requests behind a held-back batch that were looked at and could not go first: (head
    /// commit, until when they are not looked at again). A new commit is looked at at once.
    #[serde(default)]
    pub passed_over: BTreeMap<u64, (String, u64)>,
    /// How many steps in a row could not read what pauses and freezes the queue (it holds, and
    /// the overview says so once this is more than a few).
    #[serde(default)]
    pub rules_unread: u32,
    /// The last pull request the look-ahead of `batch::pick` reached in its rotation.
    #[serde(default)]
    pub look_after: u64,
    /// The same for the pull requests that a freeze or a closed window holds back.
    #[serde(default)]
    pub held_look_after: u64,
    /// When each pull request entered the queue, as the queue first saw it (seconds): the order
    /// among pull requests of the same priority.
    #[serde(default)]
    pub entered: BTreeMap<u64, u64>,
    /// Who opened each queued pull request and the priority it has (`order::note_who`): what the
    /// waiting list of `queue status` shows beside it.
    #[serde(default)]
    pub who: BTreeMap<u64, (String, u32)>,
    /// In how many steps in a row a pull request in `entered` was not in the queue: it is forgotten
    /// when it has been away for `order::ABSENT` of them, not on the first listing it is missing from.
    #[serde(default)]
    pub missed: BTreeMap<u64, u32>,
    /// Pull requests to point at another base branch (to the branch given), until GitHub has done it
    /// or refused.
    #[serde(default)]
    pub retarget: BTreeMap<u64, Move>,
    /// Why the last try at each of those failed (a call that did not go through): what a person is told.
    #[serde(default)]
    pub retarget_err: BTreeMap<u64, String>,
    /// Pull requests GitHub refused to point at another base branch, with what it said: not offered again.
    #[serde(default)]
    pub refused: BTreeMap<u64, String>,
    /// Pull requests taken out of the queue whose stack above them has still to be taken out. The debt
    /// is written (and kept) before the pull request is taken out, and paid with back-off.
    #[serde(default)]
    pub cascade: Vec<Owed>,
    /// How many pull requests have landed through this queue: what a waiting pull request is asked
    /// again for (a dependency of it may have been one of them).
    #[serde(default)]
    pub landings: u64,
    /// What each pull request was last told about its unreadable list of changed files, as (head commit, words).
    #[serde(default)]
    pub unread: BTreeMap<u64, (String, String)>,
    /// What was last asked about whether a waiting pull request could go in ahead of a batch under
    /// test, by head commit (see `order::interrupt`).
    #[serde(default)]
    pub probed: BTreeMap<u64, Probed>,
    /// How many times the test each queued pull request was in has been stopped for a higher priority
    /// (`order::interrupt`): a batch with a member that reached `Limits::max_interruptions` is not stopped again.
    #[serde(default)]
    pub interrupted: BTreeMap<u64, u32>,
    /// The queued pull requests that carried the label themselves at the last step: one that has lost it since
    /// was taken out by a person, and what stands on it leaves with it (`stack::lost_label`).
    #[serde(default)]
    pub own: BTreeSet<u64>,
    /// Queued pull requests that wait for a pull request below them in their stack that is not queued or was
    /// closed, since when and why: a need after `stack::WAIT_NEED`, taken out after `stack::WAIT_OUT`.
    #[serde(default)]
    pub waiting: BTreeMap<u64, Waiting>,
    /// The queue label `own` was recorded under: when the configured label is another one (a reload), `own` is
    /// built again from the listing under the new label, and nothing is taken to have lost it in that step.
    #[serde(default)]
    pub own_label: String,
    /// Members that were not listed as carrying the label and whose own read, at the last step, said they do not:
    /// one is taken out only when the next step's read agrees (a short lag on GitHub's side takes nobody out).
    #[serde(default)]
    pub stack_doubt: BTreeSet<u64>,
    /// Who the next step reads fresh before anything else (see `Hub::fresh`): the batch under test, the ones
    /// next in line and every pull request below them.
    #[serde(default)]
    pub front: Vec<u64>,
    /// When each pull request in `entered` that is not queued was first missing (seconds): it is forgotten when
    /// it has been missing for `order::ABSENT` steps and `order::ABSENT_FOR` seconds.
    #[serde(default)]
    pub away: BTreeMap<u64, u64>,
    /// Batches that failed since the queue last had no split to test: the parents of the halves.
    #[serde(default)]
    pub trail: Vec<crate::scopes::FailedBatch>,
    /// What the hub still owes the batches that ended (see `Hub::owing`), kept over a restart.
    #[serde(default)]
    pub owed: Vec<String>,
    /// Batches (their members, and the base now) that were red on a base that was not the base any more and
    /// were built again on the present one before anybody was named (`verdict::recheck`): once for each.
    #[serde(default)]
    pub rechecked: Vec<(Vec<u64>, String)>,
    /// Pull requests whose tests alone said nothing about the content (a cancelled run, one that did not finish, a branch
    /// no workflow ran on): nobody is blamed, they are tested again after a growing wait and held after `stuck::STUCK_TRIES`.
    #[serde(default)]
    pub stuck: Vec<Stuck>,
    /// GitHub refuses the merge commits the queue makes on this base (`refuse`): until a reload batches land one
    /// at a time, by fast-forward to the commit that was tested.
    #[serde(default)]
    pub no_merge: Option<refuse::NoMerge>,
    /// GitHub refuses the fast-forward of the base itself too, with a text that is a property of the repository (a
    /// base that takes changes only by pull request): nothing can land here. Said to every waiting pull request, and
    /// by `doctor`; the queue asks again on the refusal's back-off, and a move that works clears it.
    #[serde(default)]
    pub no_land: Option<refuse::NoMerge>,
    /// How many times in a row a merge was given up for want of the base moving to it in time (a refusal the text of
    /// which the queue does not know): at `GIVE_UPS_MAX` it is treated like a property of the repository.
    #[serde(default)]
    pub gave_up: u32,
    /// The state was lost (or there was none): a landing a stopped queue left open is looked for on GitHub
    /// (`recover`), and how many times that was tried.
    #[serde(default)]
    pub recover: bool,
    #[serde(default)]
    pub recover_tries: u32,
}

/// A flag kept in memory only: not saved, and never a difference between two states.
#[derive(Clone, Copy, Debug, Default)]
pub struct Clock(pub u64);
impl PartialEq for Clock {
    fn eq(&self, _: &Self) -> bool {
        true
    }
}
impl Eq for Clock {}

#[derive(Clone, Copy, Debug, Default)]
pub struct InMemory(pub bool);
impl PartialEq for InMemory {
    fn eq(&self, _: &Self) -> bool {
        true
    }
}
impl Eq for InMemory {}

impl State {
    /// Called at the start of every pass for every queue, whatever the pass goes on to do: the look
    /// before this one was good only if the last pass's step said so, and this pass has looked at
    /// nothing yet.
    pub fn begin_pass(&mut self) {
        self.prior = InMemory(std::mem::take(&mut self.looked.0));
        self.chained = InMemory(std::mem::take(&mut self.tried.0));
    }

    /// A time limit counts only time the queue KNOWS it could not look. Blind time is the stretch
    /// from the last good look to the next good look when a step in between ended in an error or was
    /// held by the rate-limit stop, and from the `seen_at` of the file to the first good look of a
    /// new process. A good look followed by a good look is never blind, however far apart (a slow
    /// pass is not a blind one). At the start of a step whose pass follows one that did not look well (`prior`),
    /// every running clock (the batch in flight, every wait, `hub`'s own) moves forward by the time
    /// since `seen_at`, and `seen_at` becomes `now`, so consecutive failed steps add up to the whole
    /// stretch once. A clock that went backwards moves nothing.
    fn mind_the_blind(&mut self, hub: &mut dyn Hub, now: u64) {
        if self.prior.0 {
            return;
        }
        let Some(at) = self.seen_at else { return };
        let shift = now.saturating_sub(at);
        self.seen_at = Some(now.max(at));
        if shift == 0 {
            return;
        }
        for b in self.cur.iter_mut().chain(self.spec.iter_mut()) {
            b.started = b.started.saturating_add(shift);
        }
        for t in self.wait_since.values_mut() {
            *t = t.saturating_add(shift);
        }
        hub.clocks_forward(shift);
    }
}

/// A write of the protections that failed for one pull request: at which head, how often, when
/// it is tried again, and whether it was given up (reported once, until the head changes).
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Failed {
    pub head: String,
    pub tries: u32,
    pub retry_at: u64,
    pub why: String,
    pub given_up: bool,
    /// When the write was last tried: a success elsewhere wakes the one tried longest ago, never
    /// one tried in the last ten minutes.
    #[serde(default)]
    pub last_at: u64,
}

/// What was last written about the protections of one pull request.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Written {
    pub head: String,
    pub digest: u64,
    /// The deployment that carries the verdict, updated in place (reporting by deployments).
    #[serde(default)]
    pub deployment: Option<u64>,
    /// The comment of the report was written (so turning `post_comment` off removes it).
    #[serde(default)]
    pub commented: bool,
    /// The comment could not be written or removed: why, and when it is tried again. The check run
    /// above does not wait for it.
    #[serde(default)]
    pub comment_why: String,
    #[serde(default)]
    pub comment_retry_at: u64,
}

impl State {
    fn remember(&mut self, tree: &str, green: bool, tip: &str) {
        if tree.is_empty() {
            return;
        }
        if green {
            self.proofs.retain(|(t, _)| t != tree);
            self.proofs.push_back((tree.to_string(), tip.to_string()));
            while self.proofs.len() > KNOWN_MAX {
                self.proofs.pop_front();
            }
        }
        self.known.retain(|(t, _)| t != tree);
        self.known.push_back((tree.to_string(), green));
        while self.known.len() > KNOWN_MAX {
            self.known.pop_front();
        }
    }
    fn proof(&self, tree: &str) -> Option<&str> {
        self.proofs.iter().find(|(t, _)| t == tree).map(|(_, c)| c.as_str())
    }
    fn recall(&self, tree: &str) -> Option<bool> {
        self.known.iter().find(|(t, _)| t == tree).map(|(_, g)| *g)
    }
}


fn members_of(b: &Build) -> Vec<Pr> {
    b.prs.iter().enumerate().map(|(i, n)| Pr { number: *n, head_sha: b.heads.get(i).cloned().unwrap_or_default() }).collect()
}

/// The pass's one read of the ready pull requests, which `step` is handed. The chains at the front of the queue are
/// read fresh before it (`Hub::fresh`): what a person changed on a pull request below them is seen in this pass. A
/// failed read says nothing; the rotation and the checks before a build and before the base moves ask again.
pub fn read_ready(state: &State, hub: &mut dyn Hub) -> Result<Vec<Pr>, String> {
    if !state.front.is_empty() {
        let _ = hub.fresh(&state.front);
    }
    hub.ready()
}

/// One step. It works on a copy of the state and keeps the copy only when the step succeeded, so a
/// failed call (a branch that could not be built, a test that could not be started) leaves the
/// state as it was, parts with their rounds, suspects and culprits included, and the next step
/// tries again; what a stack is owed for a pull request taken out is kept either way
/// (`State::cascade`: written down before the pull request is taken out, `Hub::checkpoint`). `queued` is
/// the pass's one read of the ready pull requests (`Hub::ready`): the step does not ask for it again, except
/// after it has itself taken something out (`stack::finish_now`).
///
/// Two layers. `step_inside` decides, and what stops the queue is read first: a pause (or rules
/// that cannot be read) ends it there, so nothing is built, tested or landed, and a pause also
/// stops what this wrapper would start. What stands between the pause and the work is settling,
/// which a pause does not hold: what earlier steps still owe to a stack (a base to point, a stack
/// to take out, `stack::finish`) is paid, and the order in which pull requests entered is kept. The
/// wrapper around it is the settling of what has already happened, and a pause does not hold it
/// either: the hub is handed what it still owed before a restart (`Hub::owe`), hears of the batch
/// that ended in this step, a pause cancelling the one under test included (`Hub::ended`), and
/// what is still owed is kept in the state (`State::owed`). A pause stops moves of the base and new
/// tests, not the cleaning up after a batch that is over.
pub fn step(state: &mut State, hub: &mut dyn Hub, lim: &Limits, now: u64, queued: &[Pr]) -> Result<Did, String> {
    hub.stepping(now);
    state.at = Clock(now);
    {
        let live: std::collections::BTreeSet<u64> = queued.iter().map(|p| p.number).chain(state.builds().flat_map(|b| b.prs.iter().copied())).chain(state.pending.iter().flat_map(|p| p.prs.iter().copied())).collect();
        telling::begin(state, now, &live);
    }
    state.mind_the_blind(hub, now);
    hub.owe(&state.owed);
    let before: Vec<String> = state.builds().map(|b| b.tip.clone()).collect();
    let mut work = state.clone();
    let did = step_inside(&mut work, hub, lim, now, queued);
    if did.is_ok() {
        *state = work;
        // The one place a batch ends: whichever way it did, the hub hears of it.
        for tip in before.iter().filter(|t| !state.builds().any(|b| b.tip == **t)) {
            hub.ended(tip);
        }
    } else {
        // A debt written down for a stack before its pull request was taken out stands, whatever else failed;
        // so does what a landing wrote down before the base moved (`owe`): the next step asks the base.
        state.cascade = work.cascade;
        state.closing = work.closing;
        state.landed = work.landed;
    }
    state.owed = hub.owing();
    // A step that failed, or that the rate limit held back, was no look.
    state.looked = InMemory(did.is_ok() && hub.stopped().is_none());
    if state.looked.0 {
        state.seen_at = Some(now.max(state.seen_at.unwrap_or(0)));
    }
    did
}

fn step_inside(state: &mut State, hub: &mut dyn Hub, lim: &Limits, now: u64, queued: &[Pr]) -> Result<Did, String> {
    state.telling.left = lim.told.max(1);
    if !state.expulsions.is_empty() {
        if let Some(did) = guard::finish(state, hub, queued)? {
            return Ok(did);
        }
    }
    // What earlier landings left to do comes first, whatever stops the queue: the commit is in the
    // base already, so closing the pull request it landed is settling, not a push or a merge
    // (`owe`). It never fails the step.
    owe::settle(state, hub, now);
    // A queue that lost its state finds a landing a stopped one left open, from GitHub alone.
    if let Some(d) = recover::land_ref(state, hub)? {
        return Ok(d);
    }
    let mut tell = gate::Telling::new();
    // What stops the queue is read first. When it cannot be read nothing starts and nothing
    // lands: that is the safe side of not knowing whether a pause or a freeze is in force.
    let rules = match hub.rules() {
        Ok(r) => {
            state.rules_unread = 0;
            match r.pause.clone() {
                Some(p) => Err(p.reason),
                None => Ok(r),
            }
        }
        Err(e) => {
            state.rules_unread = state.rules_unread.saturating_add(1);
            Err(freeze::unread(&e))
        }
    };
    // A refusal named a property of the repository an hour ago: the queue asks again (a reload does too).
    if state.no_merge.as_ref().is_some_and(|n| n.over(now)) {
        state.no_merge = None;
    }
    // What earlier steps still owe is settled whatever is stopped, a pause included: a stack whose
    // bottom left and is not yet taken out, a base not yet moved. What stands on a pull request that
    // left, and is still queued, is not built until it has been taken out; the rest of the queue
    // goes on.
    let paid = stack::finish(state, hub, queued, now)?;
    // What was just taken out is no longer queued; what is blocked is not built on.
    let queued: Vec<Pr> = queued.iter().filter(|p| !paid.taken.contains(&p.number) && !paid.blocked.contains(&p.number)).cloned().collect();
    // When pull requests were first seen is kept on every step, and only when the step went through.
    let (entered, missed, away) = order::enter(&state.entered, &state.missed, &state.away, &queued, now);
    let numbers: Vec<u64> = queued.iter().map(|p| p.number).collect();
    let did = run(state, hub, lim, now, &queued, &entered, &rules, &mut tell)?;
    state.interrupted.retain(|n, _| entered.contains_key(n));
    state.own = paid.own;
    state.own_label = paid.own_label;
    state.stack_doubt = paid.doubt;
    state.waiting = paid.waiting;
    state.front = stack::front(state, hub, lim, &entered, &numbers);
    state.entered = entered;
    state.missed = missed;
    state.away = away;
    Ok(did)
}

/// What the step does once what earlier steps owe is paid: a landing that was prepared moves the base first
/// (a pause, a freeze or a closed window is looked at again right before it does: `land::move_base`), or is found
/// to have moved it already, or waits while everything else goes on, except landing. A pause comes before the
/// work, so under one nothing is built or tested; the words are said every step, and taken back, from the one
/// budget of the step.
#[allow(clippy::too_many_arguments)]
fn run(state: &mut State, hub: &mut dyn Hub, lim: &Limits, now: u64, queued: &[Pr], entered: &BTreeMap<u64, u64>, rules: &Result<Rules, String>, tell: &mut gate::Telling) -> Result<Did, String> {
    let waits = match land::settle(state, hub, lim, now, queued, rules)? {
        land::Settled::Ended(d) => return Ok(d),
        land::Settled::Waits(d) => Some(d),
        land::Settled::Free => None,
    };
    tell.landing = waits.as_ref().and_then(land::waiting_words).or_else(|| state.no_land.as_ref().map(|n| n.words_land()));
    let did = match rules {
        // A pause comes first: nothing is tested and nothing lands, whatever else is true.
        Err(why) => freeze::paused(state, hub, why, queued)?,
        Ok(rules) => {
            freeze::resumed(state, hub, queued);
            tell.notice = rules.notice.clone();
            let did = work(state, hub, lim, now, queued, entered, rules, tell)?;
            // The words do not wait for a free place or a step with nothing else to do: what is said of the base,
            // of the landing and of a pause or a freeze, and what is taken back, goes on every step. A step that
            // ended on a hold has just read the members and said it (`merge_gate`): reading them again in the same
            // step would count as the read the next step is to make (`Reader::unread_pending`).
            if tell.wanted(state) && !matches!(did, Did::Held(_)) {
                // What cannot be read now is asked again in the next step: the step did its work, and keeps it.
                if let Ok(layout) = hub.layout(queued) {
                    let _ = gate::admit(state, hub, tell, rules, now, queued.to_vec(), &layout, lim);
                }
            }
            did
        }
    };
    Ok(match (waits, did) {
        // Nothing else moved: the step is the landing's, as it was when it ended the step.
        (Some(w), Did::Idle | Did::Waiting(_)) => w,
        (_, d) => d,
    })
}

/// Everything but the landing that was prepared: read what CI said, start what may start.
#[allow(clippy::too_many_arguments)]
fn work(state: &mut State, hub: &mut dyn Hub, lim: &Limits, now: u64, queued: &[Pr], entered: &BTreeMap<u64, u64>, rules: &Rules, tell: &mut gate::Telling) -> Result<Did, String> {
    // A base known red, or one whose test said nothing, is tested on one batch at a time (`doubt::calmed`).
    let calm;
    let lim = if state.doubt.calm() {
        calm = doubt::calmed(lim);
        &calm
    } else {
        lim
    };
    if let Some(d) = doubt::watch(state, hub, lim, now)? {
        return Ok(d);
    }
    if state.cur.is_some() {
        // What waits behind the batches under test is told what it waits for, once the step's answer is known.
        let stops = freeze::waiting_behind(state, hub, rules, queued, now)?;
        let did = current(state, hub, lim, now, queued, entered, rules, &stops, tell);
        telling::announce_batch(state, hub, queued);
        return did;
    }
    // Nothing needs an answer: may another batch start, and which?
    fill::next(state, hub, lim, now, queued, entered, rules, tell)
}

/// Batches are under test: are they still what would land, what has CI said, and may another start?
#[allow(clippy::too_many_arguments)]
fn current(state: &mut State, hub: &mut dyn Hub, lim: &Limits, now: u64, queued: &[Pr], entered: &BTreeMap<u64, u64>, rules: &Rules, stops: &Stops, tell: &mut gate::Telling) -> Result<Did, String> {
    if let Some(d) = gate::recheck(state, hub, queued)? {
        return Ok(d);
    }
    if let Some(d) = verdict::base_moved(state, hub, lim)? {
        return Ok(d);
    }
    if let Some(d) = order::make_room(state, hub, lim, rules, stops, queued, entered, now)? {
        return Ok(d);
    }
    if let Some(d) = verdict::judge(state, hub, lim, now, queued, rules)? {
        // A green batch that a freeze or a closed window holds back moves nothing, and it is chosen again at every
        // step: what a free place may start is not kept from starting by it.
        if !matches!(d, Did::Frozen(_) | Did::Scheduled(..)) {
            return Ok(d);
        }
        return Ok(match fill::next(state, hub, lim, now, queued, entered, rules, tell)? {
            started @ Did::Started(_) => started,
            _ => d,
        });
    }
    fill::next(state, hub, lim, now, queued, entered, rules, tell)
}

#[cfg(test)]
mod tests;
