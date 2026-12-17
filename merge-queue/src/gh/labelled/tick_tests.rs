//! The loop's own step (`tick`) on top of the real shared read, against a GitHub in memory, with a
//! batch under test: what an answer that is empty (or says nothing, or cannot be believed) does to a
//! queue that is in the middle of a test, and what a change inside the window the read leaves blind
//! does to a batch that is about to be built or landed. The hub is the part that is not GitHub: it
//! reads through `Shared` like the real one does, the clock is the test's, and the rest records.
use super::tests::REPO;
use super::*;
use crate::core::{Build, Hub, Limits, Pr, State, Verdict};
use crate::gh::fake::{Gh, LABEL};
use crate::{closable, parse, tick, wanted, Queue, Repo};
use std::sync::atomic::{AtomicU64, Ordering as Ord};
use std::sync::Mutex;

const LIM: Limits = Limits { batch_max: 4, timeout_secs: 0, no_ci_secs: 0, skip_identical: false, reuse_red: false, retries: 0, backoff: crate::core::Backoff::TODAY, reset_on_external_merge: true, told: 25, rules: Vec::new(), max_interruptions: 2, plan: crate::core::Plan::TODAY };

/// What the queue did to the repository: the writes, in order.
#[derive(Default)]
struct Done {
    called_off: Vec<String>,
    built: Vec<Vec<u64>>,
    forwarded: Vec<String>,
    ejected: Vec<u64>,
}

struct World {
    gh: Arc<Mutex<Gh>>,
    shared: Shared,
    clock: Arc<AtomicU64>,
    done: Arc<Mutex<Done>>,
    runs: Arc<Mutex<Verdict>>,
    file: String,
}

struct Sim {
    gh: Arc<Mutex<Gh>>,
    shared: Shared,
    clock: Arc<AtomicU64>,
    done: Arc<Mutex<Done>>,
    runs: Arc<Mutex<Verdict>>,
}

impl Sim {
    fn now(&self) -> Mono {
        Mono(self.clock.load(Ord::SeqCst))
    }
}

impl Hub for Sim {
    fn ready(&mut self) -> Result<Vec<Pr>, String> {
        Ok(crate::core::ready_on(&self.labelled_all()?, "main", LABEL))
    }
    fn labelled_all(&mut self) -> Result<Arc<Vec<Labelled>>, String> {
        let now = self.now();
        self.shared.read(REPO, LABEL, &mut *self.gh.lock().unwrap(), now)
    }
    fn base_branch(&self) -> String {
        "main".into()
    }
    fn queue_label(&self) -> String {
        LABEL.into()
    }
    fn label_gone(&mut self) -> bool {
        self.shared.gone(REPO, LABEL)
    }
    fn fresh(&mut self, numbers: &[u64]) -> Result<Vec<Labelled>, String> {
        let now = self.now();
        self.shared.fresh(REPO, LABEL, numbers, &mut *self.gh.lock().unwrap(), now)
    }
    fn landed(&mut self, members: &[Pr], _tip: &str) {
        let now = self.now();
        self.shared.took_out(REPO, LABEL, &members.iter().map(|p| p.number).collect::<Vec<_>>(), now);
    }
    fn checks(&mut self, _: &str) -> Result<Verdict, String> {
        Ok(Verdict::Green)
    }
    fn runs(&mut self, _: &str) -> Result<Verdict, String> {
        Ok(*self.runs.lock().unwrap())
    }
    fn going(&mut self, _: &str) -> Result<bool, String> {
        Ok(*self.runs.lock().unwrap() == Verdict::Pending)
    }
    fn base_sha(&mut self) -> Result<String, String> {
        Ok("b".into())
    }
    fn tree(&mut self, sha: &str) -> Result<String, String> {
        Ok(format!("tree of {sha}"))
    }
    fn build(&mut self, _: &str, prs: &[Pr]) -> Result<(String, Vec<u64>), String> {
        let numbers: Vec<u64> = prs.iter().map(|p| p.number).collect();
        self.done.lock().unwrap().built.push(numbers.clone());
        Ok(("tip".into(), numbers))
    }
    fn start_test(&mut self, _: &str, _: usize) -> Result<(), String> {
        Ok(())
    }
    fn fast_forward(&mut self, sha: &str, _: crate::core::MoveToken) -> Result<bool, String> {
        self.done.lock().unwrap().forwarded.push(sha.into());
        Ok(true)
    }
    fn eject(&mut self, pr: u64, _: &str) -> Result<(), String> {
        self.done.lock().unwrap().ejected.push(pr);
        Ok(())
    }
    fn retry(&mut self, _: &str) -> Result<bool, String> {
        Ok(false)
    }
    fn call_off(&mut self, sha: &str) -> Result<(), String> {
        self.done.lock().unwrap().called_off.push(sha.into());
        Ok(())
    }
}

impl World {
    /// `labelled` pull requests of `o/big` on `main`, each with the queue's label.
    fn new(name: &str, labelled: usize) -> World {
        let mut gh = Gh::default();
        for _ in 0..labelled {
            gh.add(REPO, "main", true);
        }
        let file = std::env::temp_dir().join(format!("merge-queue-tick-{}-{name}.json", std::process::id())).to_str().unwrap().to_string();
        World { gh: Arc::new(Mutex::new(gh)), shared: Shared::default(), clock: Arc::new(AtomicU64::new(1000)), done: Default::default(), runs: Arc::new(Mutex::new(Verdict::Pending)), file }
    }

    fn queue(&self, state: State) -> Queue {
        let hub = Sim { gh: self.gh.clone(), shared: self.shared.clone(), clock: self.clock.clone(), done: self.done.clone(), runs: self.runs.clone() };
        Queue { name: "o/big@main".into(), repo: Repo { name: REPO.into(), base: Some("main".into()) }, hub: Box::new(hub), state, path: self.file.clone(), last: String::new(), tidy_err: String::new(), log: None, log_err: String::new(), surf: None, auto: None, lands: None, conflicts: None, panics: Default::default(), saved_at: 0 }
    }

    /// The batch of these pull requests, as it was when it was built and its test started.
    fn under_test(&self, prs: &[u64]) -> State {
        let gh = self.gh.lock().unwrap();
        let heads = prs.iter().map(|n| gh.pulls.iter().find(|p| p.number == *n).unwrap().head.clone()).collect();
        State { cur: Some(Build { base_sha: "b".into(), tip: "tip".into(), prs: prs.to_vec(), heads, started: 1, tree: "tree of tip".into(), tries: 0, ..Build::default() }), ..State::default() }
    }

    /// A pass of the loop at this time: the pass begins, the request log is empty, the queue steps.
    fn pass(&self, q: &mut Queue, at: u64) {
        self.clock.store(at, Ord::SeqCst);
        self.shared.begin_pass();
        self.gh.lock().unwrap().log.clear();
        tick(q, &LIM, &crate::keep::Look);
    }

    /// What the loop's look for work says in a pass at this time, and which queues it would close.
    fn looked(&self, at: u64, open: &[(&str, &str, bool)]) -> (crate::Wanted, Vec<String>) {
        let cfg = parse("state_dir = \"s\"\nowners = [\"o\"]\n").unwrap();
        self.clock.store(at, Ord::SeqCst);
        self.shared.begin_pass();
        let names: Vec<String> = open.iter().map(|q| q.1.to_string()).collect();
        let w = wanted(&cfg, &self.shared, &mut *self.gh.lock().unwrap(), &mut crate::gh::label_io::Roots::new("t"), &names, Mono(at));
        let live: Vec<String> = w.repos.iter().map(crate::key).collect();
        let closed = closable(open.iter().copied(), &live, &w.settled);
        (w, closed)
    }

    /// The listing read before the queue steps (what an earlier pass left in the shared read).
    fn prime(&self, at: u64) {
        self.clock.store(at, Ord::SeqCst);
        self.shared.begin_pass();
        self.shared.read(REPO, LABEL, &mut *self.gh.lock().unwrap(), Mono(at)).unwrap();
    }

    fn requests(&self, kind: &str) -> usize {
        self.gh.lock().unwrap().count(kind)
    }

    /// Changes GitHub has made that neither of the two questions has caught up with: nothing is
    /// touched and no event is made.
    fn blind(&self, f: impl FnOnce(&mut Vec<crate::gh::fake::Pull>)) {
        f(&mut self.gh.lock().unwrap().pulls);
    }
}

impl Drop for World {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.file);
        let _ = std::fs::remove_file(format!("{}.tmp", self.file));
    }
}

fn nothing_done(w: &World) -> bool {
    let d = w.done.lock().unwrap();
    d.called_off.is_empty() && d.built.is_empty() && d.forwarded.is_empty() && d.ejected.is_empty()
}

#[test]
fn an_empty_listing_after_a_full_one_does_not_call_off_a_test_in_flight_until_it_is_confirmed() {
    let w = World::new("blind", 3);
    let mut q = w.queue(w.under_test(&[1, 2]));
    w.pass(&mut q, 1000);
    assert_eq!(q.last, "waiting for CI on [1, 2]");
    // The label vanishes from every pull request at once and GitHub says nothing about it: the
    // periodic full read is what finds a listing of nothing where there were three.
    w.blind(|p| p.iter_mut().for_each(|p| p.labels.retain(|l| l != LABEL)));
    let before = q.state.clone();
    w.pass(&mut q, 1000 + FULL_READ_EVERY);
    assert_eq!(q.last, "waiting for CI on [1, 2]", "the test goes on: the old listing stands");
    assert!(nothing_done(&w) && calm(&q.state) == calm(&before));
    assert_eq!(w.requests("label"), 0, "the label is asked about at the confirming read, not before");
    assert!(w.shared.take_notes().iter().any(|n| n.contains("not believed")));
    // Still nothing a few seconds later, and no request at all.
    w.pass(&mut q, 1000 + FULL_READ_EVERY + 10);
    assert_eq!((q.last.as_str(), w.gh.lock().unwrap().log.len()), ("waiting for CI on [1, 2]", 0));
    assert!(nothing_done(&w));
    // At the confirming read the label is there (GitHub says 200) and nothing carries it: believed.
    // The batch's members are gone from the queue, so the test is called off, as it always was.
    w.pass(&mut q, 1000 + FULL_READ_EVERY + CONFIRM_AFTER);
    assert!(q.last.starts_with("stopped the test: [1, 2] left the queue"), "{}", q.last);
    assert_eq!(w.done.lock().unwrap().called_off, vec!["tip".to_string()]);
    assert!(q.state.cur.is_none());
}

/// The state without the run of failed steps it keeps apart (see `core::failing`).
fn calm(s: &State) -> State {
    State { failing: None, ..s.clone() }
}

#[test]
fn a_label_that_does_not_exist_leaves_the_queue_as_it_is_and_says_so_in_the_pass_and_the_look_for_work() {
    let w = World::new("missing", 3);
    let mut q = w.queue(w.under_test(&[1, 2]));
    w.pass(&mut q, 1000);
    w.gh.lock().unwrap().delete_label(REPO, LABEL);
    w.pass(&mut q, 1000 + FULL_READ_EVERY);
    let at = 1000 + FULL_READ_EVERY + CONFIRM_AFTER;
    let before = q.state.clone();
    w.pass(&mut q, at);
    let said = "the label `ready-to-merge` does not exist in o/big";
    assert!(q.last.contains(said), "{}", q.last);
    assert!(nothing_done(&w), "no run cancelled, no batch dropped, nothing dequeued");
    assert_eq!(calm(&q.state), calm(&before), "the batch is as it was (a run of failed steps is kept apart)");
    assert!(w.shared.take_notes().iter().any(|n| n.contains(said)));
    // The look for work (the loop's status and what it closes): the problem is named, the repository
    // is not settled, the queues that were open stay open, and the one that has the batch stays.
    let open = [("o/big@main", REPO, true), ("o/big@dev", REPO, false)];
    let (found, closed) = w.looked(at + 1, &open);
    assert!(found.problems.iter().any(|p| p.contains(said)), "{:?}", found.problems);
    assert!(!found.settled.contains(&REPO.to_lowercase()));
    assert_eq!(closed, Vec::<String>::new());
    assert!(found.repos.iter().any(|r| r.name == REPO && r.base.as_deref() == Some("main")), "the queues the last good read had stay wanted");
    // The label is made again and put back: the queue goes on with the batch it had.
    {
        let mut gh = w.gh.lock().unwrap();
        gh.deleted.clear();
        for n in 1..=3 {
            gh.label(REPO, n);
        }
    }
    w.pass(&mut q, at + FULL_READ_EVERY);
    assert_eq!(q.last, "waiting for CI on [1, 2]");
    assert!(nothing_done(&w));
}

#[test]
fn a_restart_with_a_batch_under_test_and_a_label_that_is_gone_calls_nothing_off_and_closes_nothing() {
    // The program starts: no listing, a state with a batch of #1 and #2 under test, and a label that was
    // deleted while it was down. The first read says "none"; `open` told the reader what the state holds.
    let w = World::new("restart", 3);
    w.gh.lock().unwrap().delete_label(REPO, LABEL);
    w.shared.seed(REPO, LABEL, &[1, 2]);
    let mut q = w.queue(w.under_test(&[1, 2]));
    let before = q.state.clone();
    w.pass(&mut q, 1000);
    assert!(nothing_done(&w) && calm(&q.state) == calm(&before), "the batch is as it was");
    assert!(q.last.contains("not believed"), "{}", q.last);
    // The look for work says the same, does not call the repository settled, and closes nothing.
    let open = [("o/big@main", REPO, false)];
    let (found, closed) = w.looked(1010, &open);
    assert!(found.problems.iter().any(|p| p.contains("not believed")), "{:?}", found.problems);
    assert!(!found.settled.contains(&REPO.to_lowercase()) && closed.is_empty());
    // The confirming read: the label does not exist. The batch is as it was, and the words say why.
    w.pass(&mut q, 1000 + CONFIRM_AFTER);
    assert!(q.last.contains("the label `ready-to-merge` does not exist in o/big"), "{}", q.last);
    assert!(nothing_done(&w) && calm(&q.state) == calm(&before));
    let (found, closed) = w.looked(1000 + CONFIRM_AFTER + 1, &open);
    assert!(found.problems.iter().any(|p| p.contains("treated as gone")), "the countdown is in the status: {:?}", found.problems);
    assert!(closed.is_empty());
}

#[test]
fn a_label_missing_for_six_hours_calls_the_batch_off_and_lets_the_queue_close() {
    let w = World::new("gone", 3);
    let mut q = w.queue(w.under_test(&[1, 2]));
    w.pass(&mut q, 1000);
    w.gh.lock().unwrap().delete_label(REPO, LABEL);
    w.pass(&mut q, 1000 + FULL_READ_EVERY);
    let found = 1000 + FULL_READ_EVERY + CONFIRM_AFTER;
    w.pass(&mut q, found);
    let before = q.state.clone();
    for k in 1..MISSING_FOR / FULL_READ_EVERY {
        w.pass(&mut q, found + k * FULL_READ_EVERY);
        assert!(nothing_done(&w) && calm(&q.state) == calm(&before), "{k} x 5 minutes: still waiting for the label");
    }
    // Six hours: gone. The empty listing is what the loop already knows how to answer.
    w.pass(&mut q, found + MISSING_FOR);
    assert!(q.last.starts_with("stopped the test: [1, 2] left the queue"), "{}", q.last);
    assert_eq!(w.done.lock().unwrap().called_off, vec!["tip".to_string()]);
    assert!(q.state.cur.is_none() && q.state.pending.is_empty());
    let (found, closed) = w.looked(found + MISSING_FOR + 1, &[("o/big@main", REPO, false)]);
    assert!(found.settled.contains(&REPO.to_lowercase()), "the read succeeded: the repository is settled");
    assert_eq!(closed, vec!["o/big@main".to_string()], "the queue closes");
}

#[test]
fn a_member_that_changed_inside_the_window_the_read_leaves_blind_is_not_built_into_a_batch() {
    let w = World::new("build", 3);
    // The listing is read; the batch is built a minute later from what the questions still say.
    w.prime(1000);
    // In between, #2 loses its label and #3 gets a new commit, and neither question has heard of it.
    w.blind(|p| {
        p[1].labels.retain(|l| l != LABEL);
        p[2].head = "pushed".into();
    });
    let mut q = w.queue(State::default());
    w.pass(&mut q, 1060);
    assert_eq!(w.gh.lock().unwrap().log, vec!["probe", "events", "fresh"], "the two questions say 304, then one request about the members");
    assert_eq!(w.done.lock().unwrap().built, vec![vec![1]], "only #1 is built in");
    assert_eq!(q.state.cur.as_ref().map(|b| (b.prs.clone(), b.heads.clone())), Some((vec![1], vec!["sha1".to_string()])));
    assert_eq!(q.last, "testing [1]");
}

#[test]
fn a_member_that_changed_inside_the_window_is_not_landed_and_the_rest_goes_on() {
    let w = World::new("land", 3);
    let mut q = w.queue(w.under_test(&[1, 2, 3]));
    w.pass(&mut q, 1000);
    assert_eq!(q.last, "waiting for CI on [1, 2, 3]");
    *w.runs.lock().unwrap() = Verdict::Green;
    // CI is green; in the last seconds #2 was closed without the questions having heard of it.
    w.blind(|p| p[1].open = false);
    w.pass(&mut q, 1010);
    assert!(q.last.starts_with("stopped the test: [2] left the queue"), "{}", q.last);
    assert!(w.done.lock().unwrap().forwarded.is_empty(), "the base branch was not moved");
    assert_eq!(w.requests("fresh"), 1, "one request for the landing");
    assert!(q.state.cur.is_none() && q.state.pending.front().map(|p| &p.prs) == Some(&vec![1, 3]));
}

#[test]
fn a_landing_leaves_the_pull_requests_out_of_the_queue_though_github_still_lists_them() {
    let w = World::new("landed", 2);
    let mut q = w.queue(w.under_test(&[1, 2]));
    w.pass(&mut q, 1000);
    *w.runs.lock().unwrap() = Verdict::Green;
    w.pass(&mut q, 1010);
    assert!(q.last.starts_with("merged [1, 2]"), "{}", q.last);
    assert_eq!(w.done.lock().unwrap().forwarded, vec!["tip".to_string()]);
    // GitHub still lists both as open and labelled for a while (it has not caught up with the move
    // of the base branch): the queue is not told they are ready again, and this is not a drop.
    w.pass(&mut q, 1020);
    assert_eq!(q.last, "idle");
    assert_eq!(w.done.lock().unwrap().built.len(), 0);
    assert_eq!(w.requests("label"), 0);
    // And once GitHub agrees (merged, so closed) nothing is held in the record any more.
    {
        let mut gh = w.gh.lock().unwrap();
        gh.close(REPO, 1);
        gh.close(REPO, 2);
    }
    w.pass(&mut q, 1030);
    assert_eq!(q.last, "idle");
    assert!(w.shared.take_notes().is_empty());
}

#[test]
fn a_repository_the_search_names_with_no_labelled_pull_request_for_an_hour_is_read_when_the_search_runs() {
    // 300 repositories of one owner, each with a labelled pull request when the search first looks,
    // 5 of them with a queue open. Then 295 of them lose the label, while the search's index stays
    // behind and keeps naming them (it is some minutes behind GitHub). What a pass costs.
    let cfg = parse("state_dir = \"s\"\nowners = [\"me\"]\n").unwrap();
    let (shared, mut gh) = (Shared::default(), Gh::default());
    for i in 0..300 {
        gh.add(&format!("me/r{i}"), "main", true);
    }
    let open: Vec<String> = (0..5).map(|i| format!("me/r{i}")).collect();
    let pass = |gh: &mut Gh, at: u64| {
        shared.begin_pass();
        gh.log.clear();
        let w = wanted(&cfg, &shared, gh, &mut crate::gh::label_io::Roots::new("t"), &open, Mono(at));
        (w.repos.len(), gh.log.len(), gh.count("search"))
    };
    // The first pass: the search (3 pages of 100 for 300), then each repository in full (2 questions and 1 page).
    assert_eq!(pass(&mut gh, 0), (300, 3 + 300 * 3, 3));
    for i in 5..300 {
        let repo = format!("me/r{i}");
        gh.unlabel(&repo, 1);
        gh.lagging.insert(repo);
    }
    // A pass the search does not run in (less than DISCOVER_EVERY after it): every repository that
    // had a labelled pull request within the hour is read, as it was before.
    let (_, requests, searches) = pass(&mut gh, 10);
    assert!(searches == 0 && requests >= 600, "{requests} requests, {searches} searches");
    // Past the hour, the empty reads have not renewed it: in a pass the search does not run in, only
    // the 5 with a queue open are asked, 2 conditional requests each.
    let at = HOT_FOR + 1000;
    pass(&mut gh, at);
    let (_, requests, searches) = pass(&mut gh, at + 5);
    assert_eq!((requests, searches), (5 * 2, 0), "5 queues, 2 questions each, 0 for the other 295");
    // In the pass the search runs in, the ones it names are looked at once.
    let (_, requests, searches) = pass(&mut gh, at + DISCOVER_EVERY + 10);
    assert!(searches == 3 && (5 * 2 + 3..=5 * 2 + 3 + 295 * 2).contains(&requests), "{requests} requests, {searches} searches");
    // And the pass after it is cheap again.
    assert_eq!(pass(&mut gh, at + DISCOVER_EVERY + 15), (5, 5 * 2, 0));
}
