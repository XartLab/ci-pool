//! What the queue asks of the outside world: the `Hub` it steps over, and the plain records it
//! is answered with. Nothing here does anything itself.
use super::*;

/// Everything the queue needs from GitHub. Reads may be called freely; the last six change the
/// repository and are refused by the read-only implementation.
///
/// A method with a default body is one a hub that talks to GitHub itself may leave out. A hub that
/// holds another hub (`gh::scoped::Scoped`) must write every method and forward it: the compiler
/// accepts a missing one and the default drops the call, so `tests/layering/hubs.rs` fails until it
/// is written.
pub trait Hub {
    /// Open, non-draft pull requests on the base branch that carry the ready label, oldest first:
    /// a filter of `labelled_base`. Asked once per pass, by the loop, which hands the answer to
    /// `step` and to everything else that needs it; no step asks again.
    fn ready(&mut self) -> Result<Vec<Pr>, String>;
    /// Keep the state as it is now, durably, before a write that something depends on being recorded.
    /// Err: it could not be kept, and the write is not made. Asked before the base is moved too, so a
    /// process that dies after the move leaves a state that says what may have landed (`owe`).
    fn checkpoint(&mut self, _state: &State) -> Result<(), String> {
        Ok(())
    }
    /// Every open pull request of the repository that carries the label, on any base branch,
    /// drafts included: the repository's one read of this pass, shared by all its queues. An
    /// error means the read failed; it never means "none".
    fn labelled_all(&mut self) -> Result<std::sync::Arc<Vec<Labelled>>, String> {
        Err("this hub does not read the labelled pull requests".into())
    }
    /// The same, those on this queue's base branch (drafts included).
    fn labelled_base(&mut self) -> Result<Vec<Labelled>, String> {
        Err("this hub does not read the labelled pull requests".into())
    }
    /// The base branch this queue lands on and the label that queues a pull request: what `fresh`'s
    /// answer is judged against (`gate::fresh_split`), so that no hub can forget to.
    fn base_branch(&self) -> String;
    fn queue_label(&self) -> String;
    /// What GitHub says now about these pull requests, asked for by number in one request and never
    /// from what an earlier read left: the facts of every number that exists, whatever its label, base
    /// or state (`Labelled::state`: open, closed, merged), and nothing for a number that does not.
    /// The caller judges: a pull request of a stack's lower part is such a one. Asked just before a
    /// commit is built from pull requests and just before the base branch moves to one: the pass's
    /// listing can be minutes old, an action cannot be.
    fn fresh(&mut self, numbers: &[u64]) -> Result<Vec<Labelled>, String>;
    /// The label this hub's queue was told does not exist in the repository any more (it did not
    /// for long enough that the queue gave up waiting for it): the words of why the queued pull
    /// requests left it.
    fn label_gone(&mut self) -> bool {
        false
    }
    /// The numbers this queue has in a batch under test or waiting in `pending`, told to the reader
    /// at the end of every pass (and when the queue opens): a read that lacks one of them is held and
    /// confirmed 30 s later like any other drop, whatever its size.
    fn in_flight(&mut self, _numbers: &[u64]) {}
    /// The repository could not be reached for long enough (404, or renamed) that the queue is closed
    /// here and nothing is written to it any more.
    fn repo_lost(&mut self) -> bool {
        false
    }
    /// The queue just moved the base branch to `tip`, landing these pull requests (at the heads
    /// they were built from): they are not queued any more, though GitHub may list them as open for a
    /// few seconds. What the queue itself must remember of a landing is in its state (`State::landed`,
    /// `State::closing`), not in the hub.
    fn landed(&mut self, _members: &[Pr], _tip: &str) {}
    /// The pull request's own checks.
    fn checks(&mut self, sha: &str) -> Result<Verdict, String>;
    /// Workflow runs for a commit pushed to the test branch.
    fn runs(&mut self, sha: &str) -> Result<Verdict, String>;
    /// Whether a run of that commit has not ended yet. `runs` says Red as soon as one run has
    /// failed, while others may still be going.
    fn going(&mut self, sha: &str) -> Result<bool, String>;
    fn base_sha(&mut self) -> Result<String, String>;
    /// The tree a commit points at: two commits with the same tree hold the same files.
    fn tree(&mut self, sha: &str) -> Result<String, String>;
    /// Point the build branch at the base and merge each head into it. Returns the tip and the
    /// numbers that merged cleanly; the others conflicted.
    fn build(&mut self, base_sha: &str, prs: &[Pr]) -> Result<(String, Vec<u64>), String>;
    /// Push the built commit to the test branch of this slot: the one push CI reacts to. Slot 0
    /// is the queue's own test branch; each batch tested at the same time has a slot of its own.
    fn start_test(&mut self, sha: &str, slot: usize) -> Result<(), String>;
    /// Fast-forward the base branch. Ok(false) = the base moved meanwhile. The token is the proof that the one
    /// place that may move the base is asking (`land::move_base`, the only one that can make it), so no other
    /// part of the core can: the compiler holds that, not a count of words.
    fn fast_forward(&mut self, sha: &str, token: MoveToken) -> Result<bool, String>;
    /// Whether this pull request alone, without the others of its batch, conflicts with the base.
    /// Asked after `build` left it out: a conflict only with an earlier pull request of the batch
    /// is a reason to wait, not to take it out. Where it cannot be told, it is a conflict.
    fn conflicts_with_base(&mut self, _base_sha: &str, _pr: &Pr) -> Result<bool, String> {
        Ok(true)
    }
    /// False for a hub that only reads: what it refuses is not a refusal of GitHub's to remember.
    fn writes(&self) -> bool {
        true
    }
    /// Take the pull request out of the queue and tell its author why.
    fn eject(&mut self, pr: u64, why: &str) -> Result<(), String>;
    /// Whether the pull request carries the queue's label right now, read from GitHub, not from a list
    /// kept: a member of a stack that is queued only because one above it is has none, and a pull
    /// request whose `eject` failed half way has lost it. The default says what the listing says.
    fn carries_label(&mut self, pr: u64) -> Result<bool, String> {
        Ok(self.ready()?.iter().any(|p| p.number == pr))
    }
    /// Run the runs of a tested commit that did not pass (failed, timed out, cancelled) again.
    /// Ok(false) = they have been run as often as a run may be, so nothing was started.
    fn retry(&mut self, sha: &str) -> Result<bool, String>;
    /// Stop the runs still going on a tested commit: nobody waits for their answer any more.
    fn call_off(&mut self, sha: &str) -> Result<(), String>;
    /// What each of these pull requests touches: scopes, whether it is a barrier, its priority and
    /// the stack it is in, for what is done with them (`mode`, `capacities`, `group_batches`,
    /// `skip_intermediate_results`).
    ///
    /// The scopes come from `scopes`, and only from there: how they are found (file patterns,
    /// uploads from CI, barrier files) is the hub's business, and a pull request whose scopes are
    /// not known (its upload has not come, a file no pattern names, too many files) touches
    /// everything. Another way of finding the priority or the stack of a pull request replaces this
    /// answer and nothing else.
    fn shape(&mut self, prs: &[Pr]) -> Result<BTreeMap<u64, Shape>, String> {
        Ok(shape::of_picture(&self.scopes(prs)?))
    }
    /// The names of the checks that failed on a commit, finished ones only.
    fn failures(&mut self, _sha: &str) -> Result<Vec<String>, String> {
        Ok(Vec::new())
    }
    /// A commit of the tested `tip` merged into `base_sha`, made off to the side: its first parent is
    /// `base_sha` (where the base was when the queue looked), its second is `tip`, and no branch
    /// moves. The base is then moved to it with `fast_forward`, which is refused when the base is
    /// not `base_sha` any more: a batch is never merged into whatever the base is at that moment.
    /// `Some(base_sha)`: `tip` is already in it. None: the merge conflicts. Only the modes whose
    /// batches do not wait for each other ask, and only when what reached the base meanwhile, worked
    /// out from the base itself, shares no scope with the batch (`State::touched_since`).
    ///
    /// The commit's message ends with a line that names `members` (`land::members_line`), so that a queue that
    /// lost its state finds out from the commit alone what it landed (`land_ref`).
    fn merge_commit(&mut self, _base_sha: &str, _tip: &str, _members: &[u64]) -> Result<Option<String>, String> {
        Err("this hub cannot merge a batch into a base that moved".into())
    }
    /// The merge commit `merge_commit` made that has not been released (`release_merge`), if there is one, with
    /// the pull requests its message names: what is left when a queue stopped, or lost its state, between
    /// making a merge and recording that the base holds it. An error is a read that failed, never "none".
    fn land_ref(&mut self) -> Result<Option<LandRef>, String> {
        Ok(None)
    }
    /// Whether `ancestor` is in the history of `descendant` (or is it): one compare. An error is a
    /// read that failed, never "no".
    fn is_ancestor(&mut self, _ancestor: &str, _descendant: &str) -> Result<bool, String> {
        Err("this hub cannot compare commits".into())
    }
    /// The merge commit `merge_commit` made is not needed any more (the base holds it, or it will
    /// never be moved to): the helper branch that kept it can go. Until then the commit is the head
    /// of that branch, so it is never a commit nothing refers to. A branch that stays is harmless.
    fn release_merge(&mut self) -> Result<(), String> {
        Ok(())
    }
    /// The queue has nothing left to do: remove what it created (its build and test branches).
    fn tidy(&mut self) -> Result<(), String> {
        Ok(())
    }
    /// Which of these ready pull requests GitHub's own state keeps out for now, with the reason.
    fn holds(&mut self, _prs: &[Pr]) -> Result<Vec<(u64, String)>, String> {
        Ok(Vec::new())
    }
    /// Which of these pull requests may not land yet, with the reason: what `[queue.land]` asks and
    /// the merge protections. `tested` is the commit the batch was tested on, whose checks are
    /// read; None for a landing without a test (the pull requests' own checks then).
    fn merge_holds(&mut self, _prs: &[Pr], _tested: Option<&str>) -> Result<Vec<Hold>, String> {
        Ok(Vec::new())
    }
    /// Keep what left a batch for an unread fact in step with the state: load it once, clean it
    /// against the labelled pull requests (`ready`, when known), and write it back.
    fn sync_unread(&mut self, _state: &mut State, _ready: Option<&[Pr]>, _now: u64) {}
    /// A step begins at `now` (the time the queue's own clocks that the hub keeps are read from).
    fn stepping(&mut self, _now: u64) {}
    /// The queue was blind for `by` seconds: the hub moves its own running clocks forward by it.
    fn clocks_forward(&mut self, _by: u64) {}
    /// GitHub's rate limit holds every call back until some time: the words for it ("waiting for
    /// GitHub's rate limit until ..."). A stop is not a refusal of what was asked.
    fn stopped(&self) -> Option<String> {
        None
    }
    /// Whether this pull request, whose built commit has content CI already judged, may land
    /// without a test of its own: None when it may, else why not (a `[queue.land]` check that only
    /// tested commits report cannot be met by a head, so it is tested instead).
    fn skip_test_hold(&mut self, _p: &Pr) -> Result<Option<String>, String> {
        Ok(None)
    }
    /// Show where each pull request stands on the merge protections (check run, comment, the
    /// label of auto-queue), and return what a dry run says it would show. What it wrote is kept
    /// in `state`, so a restart rewrites nothing. Costs follow the labelled pull requests and the
    /// ones that changed since the last look.
    fn protections(&mut self, _state: &mut State, _ready: &[Pr]) -> Vec<String> {
        Vec::new()
    }
    /// Whether the merge protections or auto-queue are written at all (then `protections` wants
    /// the pass's list of labelled pull requests).
    fn protections_on(&self) -> bool {
        false
    }
    /// What each of these ready pull requests names in its description with `Depends-On:`, and
    /// what GitHub says about each of those. Pull requests that name nothing may be left out.
    fn depends(&mut self, _prs: &[Pr]) -> Result<BTreeMap<u64, Vec<(Dep, Found)>>, String> {
        Ok(BTreeMap::new())
    }
    /// The scopes of these ready pull requests and how to batch by them. Nothing declared: the
    /// default, which changes nothing.
    fn scopes(&mut self, _prs: &[Pr]) -> Result<crate::scopes::Picture, String> {
        Ok(Default::default())
    }
    /// One line for each pull request just judged, for the dry run to print.
    fn described(&mut self) -> Vec<String> {
        Vec::new()
    }
    /// Tell CI about the batch whose commit `tip` is (or is about to be) tested. Never blocks the queue.
    fn publish(&mut self, _tip: &str, _meta: &crate::scopes::Meta) {}
    /// The batch whose commit `tip` was tested has ended, however it ended (landed, failed, split,
    /// ejected, called off, built again): whatever was published for it can go. Never blocks the queue.
    fn ended(&mut self, _tip: &str) {}
    /// The tips of ended batches whose published metadata could not be removed yet.
    fn owing(&self) -> Vec<String> {
        Vec::new()
    }
    /// Hand the hub what it owed before a restart (those it does not know yet are added).
    fn owe(&mut self, _tips: &[String]) {}
    /// Why nothing may merge right now, when a person has said so on the repository (a freezing
    /// issue). Testing goes on; only landing waits.
    fn frozen(&mut self) -> Result<Option<String>, String> {
        Ok(None)
    }
    /// What has been said about when this queue may test and land: its pause, its freezes and its
    /// merge schedules. An unreadable answer is an error, never "nothing is stopped".
    fn rules(&mut self) -> Result<Rules, String> {
        Ok(Rules::default())
    }
    /// The last look, right before the base branch is moved or the test branch is pushed: what the
    /// rules say at this moment, read again, and the moment it was read at. A local read, no
    /// request, so that a pause, a freeze or a window that changed while a step was under way still
    /// stops what that step was about to do. `None`: nothing newer than what the step began with.
    /// An error: the rules cannot be read, and the queue holds.
    fn rules_now(&mut self) -> Result<Option<(Rules, u64)>, String> {
        Ok(None)
    }
    /// What the scopes of freezes and schedules can ask about these pull requests (labels,
    /// author, base branch), of these and no others. A pull request left out has none of them.
    fn facts(&mut self, _prs: &[Pr]) -> Result<BTreeMap<u64, Facts>, String> {
        Ok(BTreeMap::new())
    }
    /// What the order and the stacks are made from: what the priority rules look at in each of
    /// these pull requests, and every stack of the repository. The stacks do not depend on `prs`.
    fn layout(&mut self, _prs: &[Pr]) -> Result<Layout, String> {
        Ok(Layout::default())
    }
    /// Point a pull request at another base branch: the next member of a stack whose parent landed.
    /// The pull request is read first and left alone when it is not open or no longer stands on
    /// `mv.from` (`Gone`). Err: it did not go through (nothing answered, GitHub failed): try again.
    /// Refused: GitHub says no, and saying it again changes nothing.
    fn retarget(&mut self, _pr: u64, _mv: &Move) -> Result<Retarget, String> {
        Ok(Retarget::Done)
    }
    /// What a person has to look at that the hub keeps (chains it keeps failing to follow); see `stack::needs`.
    fn needs(&self) -> Vec<stack::Need> {
        Vec::new()
    }
    /// Say where a pull request stands, on its own page. Never blocks the queue: what could not
    /// be written is handed over once by `note`.
    fn show(&mut self, _pr: u64, _state: &str, _text: &str) {}
    /// `show`, and whether the write worked (a hub that cannot say answers yes).
    fn show_ok(&mut self, pr: u64, state: &str, text: &str) -> Wrote {
        self.show(pr, state, text);
        Wrote::Done
    }
    fn note(&mut self) -> Option<String> {
        None
    }
    /// The pull requests whose branch the last `build` rebased onto the base (merge methods that
    /// rebase), or did not (`Rebase`). One that was not stays queued with the reason shown, behind
    /// the others, and leaves after `REBASE_TRIES` refusals.
    fn rebased(&mut self) -> Vec<(u64, Rebase)> {
        Vec::new()
    }
    /// The pull requests the last `build` left out that leave the queue, with why: a squash of one
    /// whose changes the base holds already would be an empty commit (`method::in_base_already`).
    fn left_out(&mut self) -> Vec<(u64, String)> {
        Vec::new()
    }
    /// Where the test branch of this slot (`start_test`) points now; None when it cannot be told.
    fn test_tip(&mut self, _slot: usize) -> Result<Option<String>, String> {
        Ok(None)
    }
    /// What landing `tip` leaves the queue to do once the base holds it: (pull request, the commit
    /// it lands as) for each member the queue closes itself (`finish`). A squashed pull request is
    /// one: GitHub does not call it merged. Empty under the other methods.
    fn owes(&mut self, _members: &[Pr], _tip: &str) -> Result<Vec<(u64, String)>, String> {
        Ok(Vec::new())
    }
    /// Whether `commit` is `tip` or one of its ancestors.
    fn contains(&mut self, _tip: &str, _commit: &str) -> Result<bool, String> {
        Ok(false)
    }
    /// Finish a pull request that landed as `commit` (`owes`): close the issues it closes, say
    /// where it landed, close it. One closed already, or with a new commit since, is left as it is.
    fn finish(&mut self, _pr: &Pr, _commit: &str) -> Result<(), String> {
        Ok(())
    }
    /// Why the last read of the repository failed, when the reader knows what it was about (the label
    /// does not exist, the repository cannot be reached): the typed cause the remedy is chosen by.
    fn cause(&mut self) -> Option<failing::Cause> {
        None
    }
}

/// A pull request that may not land yet: the reason, and whether it can come true by itself
/// (a check that has not finished, a time not yet reached) rather than needing a person.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Hold {
    pub number: u64,
    pub why: String,
    pub waiting: bool,
    /// What it waits for is a moment (`Merge-After`): it is not bounded by the CI limit, it is left
    /// out of the batch (not taken out of the queue) and enters again when its time has come.
    pub timed: bool,
    /// What it waits for is something that could not be read from GitHub: not its fault, so it is
    /// not ejected for it; it waits longer than for a check and is then left out of the batch.
    pub unread: bool,
}

/// What GitHub answered when a pull request was pointed at another base branch.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Retarget {
    Done,
    Refused(String),
    /// The pull request merged, was closed, or was pointed elsewhere by a person: nothing is owed for it.
    Gone,
}

/// What the order and the stacks are made from (see `Hub::layout`).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Layout {
    pub attrs: BTreeMap<u64, Attrs>,
    pub stacks: Stacks,
    /// Pull requests carrying the label whose base branch is the head branch of a pull request that
    /// merged into the queue's base: with the branch to point them at. They are not queued until
    /// that is done.
    pub stranded: BTreeMap<u64, Move>,
    /// Pull requests whose changed files could not be read in full, and why: a rule on files does
    /// not apply to them.
    pub unread: BTreeMap<u64, String>,
    /// The queued pull requests that carry the label themselves: the rest are queued only because one
    /// above them is (labelling the top of a stack queues all of it).
    pub own: BTreeSet<u64>,
    /// When the queue's label was last put on each pull request (RFC 3339), where GitHub's label events
    /// say (`Labelled::labelled_at`): among pull requests of one priority that entered the queue in the
    /// same step, the one labelled first is taken first (`order::sorted`).
    pub labelled: BTreeMap<u64, String>,
}

