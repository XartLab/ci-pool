use super::*;
use super::rerun_plan::{plan_round, Act, Facts, Flaky, Kept, Look, Mend};
#[cfg(test)]
use super::rerun_plan::{plan_one, ASKED_WAIT_SECS};

/// A workflow run with a job that ended here, waiting for the run to finish so the pool can
/// act on it: run it again, or say on the pull request what happened.
pub(super) struct Rerun {
    pub(super) repo: String,
    pub(super) run_id: u64,
    pub(super) next: outcome::Next,
    /// The attempt that failed, once read from GitHub.
    pub(super) seen: u64,
    /// The distro is removing what its slots keep of the repository, off this thread: a large
    /// tree takes long to delete, and jobs that ask for memory meanwhile must be answered.
    pub(super) mend: Option<Receiver<Result<(usize, usize), String>>>,
    /// Set when the run is run again because only quarantined or known flaky tests failed:
    /// what was said of them, and the job seconds the rerun costs.
    pub(super) flaky: Option<(String, u64)>,
    /// A note that was due and could not be written (GitHub did not answer, or a limit held the
    /// request back): written first in the next round, so the step is not lost.
    pub(super) owed: Option<(note::State, Option<String>)>,
    comment_done: bool,
    check_done: bool,
    /// Rounds in which a step of this run failed (not counting waits for a limit).
    pub(super) tries: u32,
    /// Rounds the run waited for its changed files, and when the wait began.
    pub(super) waited: (u32, u64),
    pub(super) last_wait: u64,
    retry_files: bool,
    green_events: Vec<String>,
    /// The wait ended without the files: the run was decided without them, and its comment says so.
    pub(super) blind: bool,
    /// Rounds in a row in which GitHub could not be asked about the run (not counting waits for a
    /// limit), and since when (seconds since 1970; 0: the last look answered).
    pub(super) look_fails: u32,
    pub(super) failing_since: u64,
    /// The last answer about the run that was read, cut to what a note needs (`trim_run`): what the
    /// note says of a run the pool stops watching.
    pub(super) known: serde_json::Value,
    /// When GitHub was asked to run it again (seconds since 1970; 0: not asked, or the request was
    /// refused). Set before the request goes: a panic after GitHub took it, and before the round
    /// recorded it, must not send it a second time (`ASKED_WAIT_SECS`).
    pub(super) asked_at: u64,
}

impl Rerun {
    pub(super) fn new(repo: String, run_id: u64, next: outcome::Next, seen: u64) -> Rerun {
        Rerun { repo, run_id, next, seen, mend: None, flaky: None, owed: None, comment_done: false, check_done: false, tries: 0, waited: (0, 0), last_wait: 0, retry_files: false, green_events: Vec::new(), blind: false, look_fails: 0, failing_since: 0, known: serde_json::Value::Null, asked_at: 0 }
    }

    fn wait_for_files(&mut self, at: u64, read: bool) -> bool {
        self.retry_files = read;
        if self.waited.0 == 0 {
            self.waited.1 = at;
        }
        if self.waited.0 == 0 || at.saturating_sub(self.last_wait) >= 60 {
            self.waited.0 += 1;
            self.last_wait = at;
        }
        self.waited.0 <= super::testrun::WAIT_ROUNDS && at.saturating_sub(self.waited.1) < super::testrun::WAIT_SECS
    }
}

/// A run whose lookup keeps failing is not watched for ever (before: it stayed on the list as long
/// as the pool ran, asked about every minute, and carried over every restart). It is given up when
/// at least this many rounds in a row had no answer and the first of them was this long ago, or
/// when it has had none for a day whatever the count (rounds that wait for a limit do not count).
pub(super) const LOOK_GIVE_UP_FAILS: u32 = 20;
pub(super) const LOOK_GIVE_UP_SECS: u64 = 6 * 3600;
pub(super) const LOOK_GIVE_UP_MAX_SECS: u64 = 24 * 3600;

pub(super) fn lookup_exhausted(fails: u32, failing_secs: u64) -> bool {
    (fails >= LOOK_GIVE_UP_FAILS && failing_secs >= LOOK_GIVE_UP_SECS) || (fails > 0 && failing_secs >= LOOK_GIVE_UP_MAX_SECS)
}

/// Whether a pull request is likely to still read an older word of the pool for this run: a note
/// that could not be written, a rerun that was promised, or a run that was run again before (its
/// comment says "running again").
pub(super) fn owes_note(owed: bool, next: outcome::Next, seen: u64) -> bool {
    owed || matches!(next, outcome::Next::Again(_)) || seen > 1
}

/// Acts on every run of `list` with `f(run, index)`; true: the run stays. `list` was taken out of the
/// pool for the round, so a panic in `f` must not lose the runs (before: it would have lost the whole
/// list, for good): the run it panicked on stays, for up to `note::SAY_TRIES` rounds, and the others
/// go on. The panics come back with the run they were for.
pub(super) fn act_each(list: Vec<Rerun>, mut f: impl FnMut(&mut Rerun, usize) -> bool) -> (Vec<Rerun>, Vec<(String, u64, Panic)>) {
    let (mut kept, mut panics) = (Vec::new(), Vec::new());
    for (i, mut r) in list.into_iter().enumerate() {
        match caught(|| f(&mut r, i)) {
            Ok(true) => kept.push(r),
            Ok(false) => {}
            Err(p) => {
                panics.push((r.repo.clone(), r.run_id, p));
                r.tries += 1;
                if r.tries < note::SAY_TRIES {
                    kept.push(r);
                }
            }
        }
    }
    (kept, panics)
}

/// What a note reads of a run: the record cut down to those fields, to be kept in memory.
pub(super) fn trim_run(run: &serde_json::Value) -> serde_json::Value {
    let prs: Vec<serde_json::Value> = run["pull_requests"].as_array().into_iter().flatten().filter_map(|p| p["number"].as_u64()).map(|n| serde_json::json!({"number": n})).collect();
    serde_json::json!({"id": run["id"], "html_url": run["html_url"], "head_sha": run["head_sha"], "pull_requests": prs, "repository": {"private": run["repository"]["private"]}})
}

/// The runs whose bad ending the merge queue must not read as a verdict yet: a job of the run
/// has not been settled (`in_flight`), the pool is going to run it again (`again`), or it has
/// just asked GitHub to (`asked`, each with the time until which that holds).
pub fn held_set(in_flight: &[(String, u64)], again: &[(String, u64)], asked: &HashMap<(String, u64), u64>, at: u64) -> HashSet<(String, u64)> {
    let key = |r: &(String, u64)| (r.0.to_lowercase(), r.1);
    in_flight.iter().chain(again).map(key).chain(asked.iter().filter(|(_, until)| **until > at).map(|(k, _)| key(k))).collect()
}

/// What the pool must still act on is kept on disk so a restart does not forget it: runs with a
/// job running here (`again` at the next start: the stop cut the job off), and runs it already
/// decided about. One line each: `<repo> <run id> <again|say> <attempt seen>`, and `asked=<time>` when GitHub was asked to run it
/// again (so a restart inside `ASKED_WAIT_SECS` does not ask a second time).
/// A runner that was running a job when the pool was last seen: `(scope, runner id)`.
pub type Orphan = (String, u64);

/// `waiting` carries why a run is to be run again (None: only to be reported), so a restart
/// does not turn every reason into "the pool stopped". (Measured: a job killed at its memory
/// limit 3 s before a restart was reported as stopped by the pool.)
pub fn carry_text(running: &[(String, u64, Orphan)], waiting: &[(String, u64, Option<outcome::Why>, u64, u64)]) -> String {
    let mut lines: Vec<String> = running.iter().filter(|r| waiting.iter().all(|w| (&w.0, w.1) != (&r.0, r.1))).map(|(repo, run, (scope, runner))| format!("{repo} {run} again 0 {scope} {runner}")).collect();
    lines.extend(waiting.iter().map(|(repo, run, again, seen, asked)| {
        let asked = if *asked != 0 { format!(" asked={asked}") } else { String::new() };
        format!("{repo} {run} {} {seen}{asked}", again.map(|w| format!("again:{}", outcome::code(w))).unwrap_or_else(|| "say".into()))
    }));
    lines.sort();
    lines.dedup();
    lines.join("\n")
}

/// What `carry.txt` held of one run: repository, run, why it is to be run again (None: only reported), the attempt seen,
/// the runner a stop cut off, and when GitHub was asked to run it again (0: not).
pub type Carried = (String, u64, Option<outcome::Why>, u64, Option<Orphan>, u64);

pub fn carried(text: &str) -> Vec<Carried> {
    text.lines()
        .filter_map(|l| {
            let f: Vec<&str> = l.split_whitespace().collect();
            // A job cut off while it ran is "again" with no reason of its own: the pool stopped.
            let why = match *f.get(2)? {
                "again" => Some(outcome::Why::Stopped),
                k => k.strip_prefix("again:").and_then(outcome::from_code),
            };
            let orphan = f.get(4).zip(f.get(5).and_then(|n| n.parse::<u64>().ok())).filter(|o| o.1 != 0).map(|(s, n)| (s.to_string(), n));
            let asked = f.iter().skip(4).find_map(|t| t.strip_prefix("asked=")?.parse::<u64>().ok()).unwrap_or(0);
            Some((f.first()?.to_string(), f.get(1)?.parse().ok()?, why, f.get(3)?.parse().ok()?, orphan, asked))
        })
        .collect()
}

/// A job that ended on one side (slot or GitHub) waits this long for the other side.
pub(super) const SETTLE_SECS: u64 = 600;
pub(super) const RERUN_EVERY_SECS: u64 = 60;
pub(super) const RERUN_SOON_SECS: u64 = 5;

/// How long a run stays held for the merge queue after the pool asked GitHub to run it again.
/// GitHub's lists lag behind what it has accepted (measured: 7 s after a job arrived its run was
/// not in the list yet), so for a moment the run still reads as finished and failed. Too long
/// only makes the queue wait; too short lets it read the old ending as the verdict.
pub(super) const HELD_AFTER_SECS: u64 = 30;

/// What the run-again state machine keeps: jobs that ended on one side and wait for the other,
/// the runs waiting to be acted on, and what the merge queue may read of them.
pub(super) struct Reruns {
    /// Per runner name: when and how its slot ended (`None`: it vanished).
    pub(super) ends: HashMap<String, (u64, Option<outcome::Slot>)>,
    /// Per runner name: the run GitHub gave it, and the result once reported.
    pub(super) runs: HashMap<String, (u64, String, u64, String)>,
    pub(super) list: Vec<Rerun>,
    /// Runs the pool asked GitHub to run again, and until when the queue keeps waiting for that.
    pub(super) asked: HashMap<(String, u64), u64>,
    /// What the merge queue reads: see `held_set`.
    pub(super) held: Arc<Mutex<HashSet<(String, u64)>>>,
    /// What `carry.txt` holds now.
    pub(super) carry_saved: String,
    /// When the next round is due (monotonic seconds).
    pub(super) try_at: u64,
    /// A starting PR job needs its base policy before it scans the checkout.
    pub(super) paths: Option<(String, String, u64)>,
    /// What the test results of the jobs say, until their run is over.
    pub(super) tests: TestState,
}

impl Reruns {
    pub(super) fn new() -> Reruns {
        Reruns { ends: HashMap::new(), runs: HashMap::new(), list: Vec::new(), asked: HashMap::new(), held: Arc::new(Mutex::new(HashSet::new())), carry_saved: String::new(), try_at: 0, paths: None, tests: TestState::default() }
    }

    /// Decides what happens to the job a runner ran, once both the slot and GitHub have spoken
    /// (`late`: one side stayed silent for SETTLE_SECS and is taken as silent for good).
    pub(super) fn settle(&mut self, runner: &str, late: bool, budget_mb: u64, at: u64) {
        let (Some(run), end) = (self.runs.get(runner), self.ends.get(runner)) else { return };
        if !late && (end.is_none() || run.3.is_empty()) {
            return;
        }
        let slot = end.and_then(|e| e.1.clone());
        let next = outcome::next(&run.3, slot.as_ref(), budget_mb);
        log!("outcome runner={runner} repo={} run={} result={:?} next={next:?}", run.1, run.2, run.3);
        // A job the change failed: what its test results said decides, once the run is over,
        // whether the failure is the change's (`rerun_due`).
        self.tests.job_settled(runner, &run.1, run.2, next);
        if rank(next) > 0 {
            match self.list.iter_mut().find(|r| r.repo == run.1 && r.run_id == run.2) {
                Some(r) if r.asked_at != 0 || r.comment_done || r.check_done => {
                    *r = Rerun::new(run.1.clone(), run.2, next, 0);
                }
                Some(r) if rank(next) > rank(r.next) => r.next = next,
                Some(_) => {}
                None => self.list.push(Rerun::new(run.1.clone(), run.2, next, 0)),
            }
            // A job ended: its run may be over now, so look soon and not at the next minute.
            // (Measured: the comment on a red run came 64 s after the run ended.)
            self.try_at = self.try_at.min(at + RERUN_SOON_SECS);
        }
        self.runs.remove(runner);
        self.ends.remove(runner);
        self.sync_held(at);
    }

    /// Brings what the merge queue reads up to date. Called wherever a run starts, is settled,
    /// or is run again, so the queue never sees a failed run the pool still has in hand.
    pub(super) fn sync_held(&mut self, at: u64) {
        self.asked.retain(|_, until| *until > at);
        let in_flight: Vec<(String, u64)> = self.runs.values().map(|r| (r.1.clone(), r.2)).collect();
        let again: Vec<(String, u64)> = self.list.iter().filter(|r| matches!(r.next, outcome::Next::Again(_))).map(|r| (r.repo.clone(), r.run_id)).collect();
        *self.held.lock().unwrap_or_else(|e| e.into_inner()) = held_set(&in_flight, &again, &self.asked, at);
    }

    /// The runners whose job one side finished long ago (`at`: monotonic seconds). A job GitHub
    /// only reported as started is still running, however long it takes.
    pub(super) fn late(&self, at: u64) -> Vec<String> {
        let old = at.saturating_sub(SETTLE_SECS);
        self.runs.iter().filter(|(_, r)| r.0 <= old && !r.3.is_empty()).map(|(k, _)| k.clone()).chain(self.ends.iter().filter(|(_, e)| e.0 <= old).map(|(k, _)| k.clone())).collect()
    }

    /// What the carry file holds now: runs running here (`running_of` finds the runner of a job
    /// by name) and runs waiting to be acted on.
    pub(super) fn carry_now(&self, running_of: impl Fn(&str) -> Orphan) -> String {
        let running: Vec<(String, u64, Orphan)> = self.runs.iter().filter(|(_, r)| r.2 != 0).map(|(runner, r)| (r.1.clone(), r.2, running_of(runner))).collect();
        let waiting: Vec<(String, u64, Option<outcome::Why>, u64, u64)> = self.list.iter().map(|r| (r.repo.clone(), r.run_id, if let outcome::Next::Again(w) = r.next { Some(w) } else { None }, r.seen, r.asked_at)).collect();
        carry_text(&running, &waiting)
    }
}

/// One entry per run; of its jobs' endings the one that needs the most wins.
fn rank(n: outcome::Next) -> u8 {
    match n {
        outcome::Next::Again(_) => 3,
        outcome::Next::Back(_) => 2,
        outcome::Next::Passed => 1,
        outcome::Next::Left => 0,
    }
}

/// Whether a request that was sent is one whose effect may not show yet, so a repeat waits for it: only
/// GitHub taking it (201). A refusal or no answer at all is a request that is known not to have been taken.
fn is_waited_for(sent: &Result<(u16, Vec<u8>), String>) -> bool {
    matches!(sent, Ok((201, _)))
}

/// What a round did that the pool must remember.
#[derive(Default)]
struct Round {
    asked: Vec<(String, u64)>,
    again_why: Vec<&'static str>,
    mending: bool,
    /// Per run rerun for tests: what the new attempt's log says it was rerun for.
    notes: Vec<((String, u64), String, usize)>,
    /// Per run asked to run again: the attempt that ended and its red tests.
    retried: Vec<((String, u64), u64, Vec<crate::flaky::retried::Failure>)>,
}

/// What GitHub says of a run, as the JSON it sent (for the note) and as facts.
fn look_at(gh: &Gh, r: &Rerun) -> (Look, serde_json::Value) {
    match gh.fresh(&format!("/repos/{}/actions/runs/{}", r.repo, r.run_id)).and_then(|g| serde_json::from_slice::<serde_json::Value>(g.body()).map_err(|e| e.to_string())) {
        Ok(run) if run["status"] == "completed" && !run["head_sha"].as_str().is_some_and(crate::flaky::is_sha) => {
            (Look::Failed(format!("run {} has no valid head SHA", r.run_id)), serde_json::Value::Null)
        }
        Ok(run) => {
            let text = |k: &str| run[k].as_str().unwrap_or("").to_string();
            (Look::Run { status: text("status"), conclusion: text("conclusion"), attempt: run["run_attempt"].as_u64().unwrap_or(1) }, run)
        }
        Err(e) => {
            // A wait for a rate limit is said once, by the client, not once for each run.
            if !Gh::is_limit_wait(&e) {
                log!("rerun repo={} run={}: {e}", r.repo, r.run_id);
            }
            (if e.contains(": 404") { Look::Gone(e) } else { Look::Failed(e) }, serde_json::Value::Null)
        }
    }
}

/// The event line a note carries, with the sentence a run decided without its changed files owes.
fn blind_said(r: &Rerun, state: &note::State, event: Option<String>) -> Option<String> {
    if !r.blind || *state == note::State::Passed {
        return event;
    }
    Some(match event {
        Some(e) => format!("{e} {}", super::testrun::BLIND_WORDS),
        None => super::testrun::BLIND_WORDS.to_string(),
    })
}

/// The removal's state; its answer is taken only when it will be used.
fn mend_of(r: &mut Rerun, take: bool) -> Mend {
    if !take {
        return if r.mend.is_some() { Mend::Running } else { Mend::None };
    }
    match r.mend.take() {
        None => Mend::None,
        Some(rx) => match rx.try_recv() {
            Err(mpsc::TryRecvError::Empty) => {
                r.mend = Some(rx);
                Mend::Running
            }
            Ok(res) => Mend::Done(res),
            Err(_) => Mend::Done(Err("the removal ended without an answer".to_string())),
        },
    }
}

/// What the question "did it break on what a slot kept" answers. A read that failed is no answer:
/// `Unknown`, asked again next round, until the tries are used (then it is `No`, said in the log).
/// A wait for a limit is not counted.
pub(super) fn kept_from(asked: &Result<bool, String>, tries: &mut u32, repo: &str, run_id: u64) -> Kept {
    match asked {
        Ok(true) => Kept::Yes,
        Ok(false) => Kept::No,
        Err(e) => {
            if !crate::ratelimit::is_wait(e) {
                log!("kept state repo={repo} run={run_id}: {e}");
                *tries += 1;
            }
            if *tries >= note::SAY_TRIES {
                log!("kept state repo={repo} run={run_id}: could not be read in {} rounds: reported as it is, not run again", note::SAY_TRIES);
                Kept::No
            } else {
                Kept::Unknown
            }
        }
    }
}

impl Pool {
    pub(super) fn settle(&mut self, runner: &str, late: bool) {
        self.reruns.settle(runner, late, self.cfg.host.mem_budget_mb, mono());
    }

    pub(super) fn sync_held(&mut self) {
        self.reruns.sync_held(mono());
    }

    /// Runs again what the machine failed. The attempt count is GitHub's, so nothing is lost
    /// when the pool restarts, and a run is never run again more than MAX_ATTEMPTS allows.
    pub(super) fn rerun_due(&mut self) {
        if let Some((runner, repo, id)) = self.reruns.paths.take() {
            return self.send_test_paths(&runner, &repo, id);
        }
        if mono() < self.reruns.try_at {
            return;
        }
        if self.gh.waiting().is_some() {
            // GitHub asked for fewer requests: the questions about runs wait, said by the overview, and go on alone.
            self.reruns.try_at = mono() + RERUN_SOON_SECS * 6;
            return;
        }
        self.reruns.try_at = mono() + RERUN_EVERY_SECS;
        // Asking about runs and writing to them is not what starts a job: it stops before the allowance does.
        let _bg = gh::background();
        for runner in self.reruns.late(mono()) {
            self.settle(&runner, true);
            // A slot that ended with no run on record has nothing to run again.
            self.reruns.runs.remove(&runner);
            self.reruns.ends.remove(&runner);
        }
        self.reruns.runs.retain(|_, r| mono().saturating_sub(r.0) < 86_400);
        let mut watching: HashSet<_> = self.reruns.list.iter().map(|r| (r.repo.clone(), r.run_id)).collect();
        watching.extend(self.reruns.runs.values().map(|r| (r.1.clone(), r.2)));
        for (repo, id) in &self.reruns.tests.pending {
            if watching.insert((repo.clone(), *id)) {
                self.reruns.list.push(Rerun::new(repo.clone(), *id, outcome::Next::Back(outcome::Why::Failed), 0));
            }
        }
        let (mut facts, runs) = self.look_at_runs();
        let mut acts = plan_round(&facts, now());
        if acts.contains(&Act::AskKept) {
            for (i, (f, act)) in facts.iter_mut().zip(&acts).enumerate() {
                if *act == Act::AskKept {
                    // An error is not an answer: the run stays as it is and the question is asked again.
                    let asked = note::net::broke_on_kept_state(&self.gh, &f.repo, f.run_id);
                    f.kept = kept_from(&asked, &mut self.reruns.list[i].tries, &f.repo, f.run_id);
                }
            }
            acts = plan_round(&facts, now());
        }
        let mut round = Round::default();
        let mut acts: Vec<Option<Act>> = acts.into_iter().map(Some).collect();
        self.act_all(|p, r, i| match acts[i].take() {
            Some(act) => p.carry_out(r, act, &runs[i], &mut round),
            None => true,
        });
        // Keep unserved reads in arrival order ahead of reads that already had a turn.
        self.reruns.list.sort_by_key(|r| r.retry_files);
        for (k, attempt, red) in round.retried {
            self.reruns.tests.retried.note(k, attempt, &red, now());
        }
        for (k, words, n) in round.notes {
            if self.reruns.tests.notes.len() < crate::flaky::NOTES_MAX {
                self.reruns.tests.notes.insert(k, (now(), words, n));
            } else {
                self.ledger.edit(|l| l.fault(&k.0, "notes-cap", &format!("{} notes for new attempts wait: the one for run {} is not kept", crate::flaky::NOTES_MAX, k.1), now()));
            }
        }
        self.after_round_tests();
        if round.mending {
            // The answer of a removal is read soon, not at the next full round.
            self.reruns.try_at = self.reruns.try_at.min(mono() + RERUN_SOON_SECS);
        }
        for k in round.asked {
            self.reruns.asked.insert(k, mono() + HELD_AFTER_SECS);
        }
        for why in round.again_why {
            self.day.run_again(now(), why);
        }
        self.day.save(&self.state_file("day.json"));
        // What was asked of GitHub is on disk now, not at the next housekeeping: a kill in between must not ask a second time.
        self.save_carry();
        self.sync_held();
    }

    /// `each(pool, run, index)` for every run waiting (true: it stays). A panic in one is counted
    /// for this part and logged with the run it was for, and does not end the round: the part's pass
    /// still returns, so it is `fault` that says the pass went wrong (see `contain.rs`).
    pub(super) fn act_all(&mut self, mut each: impl FnMut(&mut Pool, &mut Rerun, usize) -> bool) {
        let list = std::mem::take(&mut self.reruns.list);
        let (kept, panics) = act_each(list, |r, i| each(&mut *self, r, i));
        self.reruns.list = kept;
        for (repo, run_id, p) in panics {
            let (at, message) = (p.at.clone(), p.message.clone());
            if self.fault(Concern::Reruns, p) {
                log!("contain: acting on repo={repo} run={run_id} panicked at {at}: {message}");
            }
        }
    }

    /// Asks GitHub about every run waiting, and reads the removals' answers that are due.
    fn look_at_runs(&mut self) -> (Vec<Facts>, Vec<serde_json::Value>) {
        let mut unique = HashSet::new();
        self.reruns.list.retain(|r| unique.insert((r.repo.clone(), r.run_id)));
        let (mut facts, mut runs) = (Vec::new(), Vec::new());
        let tests = &self.cfg.tests;
        self.reruns.tests.file_reads = 0;
        self.reruns.tests.expire(&self.ledger, now());
        for r in self.reruns.list.iter_mut() {
            r.retry_files = false;
            let (look, run) = look_at(&self.gh, r);
            match &look {
                // A wait for a limit is no failure of the lookup: nothing is counted.
                Look::Failed(e) if !crate::ratelimit::is_wait(e) => {
                    r.look_fails += 1;
                    if r.failing_since == 0 {
                        r.failing_since = now();
                    }
                }
                Look::Failed(_) => {}
                _ => (r.look_fails, r.failing_since) = (0, 0),
            }
            if matches!(look, Look::Gone(_)) {
                self.reruns.tests.pending.remove(&(r.repo.clone(), r.run_id));
                self.ledger.edit(|l| l.discard(&r.repo, r.run_id));
            }
            if matches!(look, Look::Run { .. }) {
                r.known = trim_run(&run);
            }
            let mut flaky = Flaky::No;
            let mut green_requests = Vec::new();
            let mut hold = false;
            if let Look::Run { status, conclusion, attempt } = &look {
                if r.seen == 0 {
                    r.seen = *attempt;
                }
                settle_pending(&self.gh, tests, &self.ledger, &mut self.reruns.tests, &r.repo, r.run_id, &run);
                hold = self.reruns.tests.pending.contains(&(r.repo.clone(), r.run_id)) || self.reruns.runs.values().any(|run| run.1 == r.repo && run.2 == r.run_id);
                let key = (r.repo.clone(), r.run_id);
                let failed = tests.rerun_flaky && !r.comment_done && !r.check_done && r.next == outcome::Next::Back(outcome::Why::Failed) && status == "completed" && conclusion == "failure";
                let pr = status == "completed" && super::green::same_repo(&run, &r.repo);
                let green = pr && conclusion == "success" && super::green::enabled(tests, &r.repo) && self.reruns.tests.green.contains_key(&key);
                let red_files = failed && *attempt <= crate::flaky::attempts(tests) && self.reruns.tests.red.get(&key).is_some_and(|jobs| jobs.iter().flatten().any(|j| !j.red.is_empty()));
                if !hold && (red_files || green) {
                    let before = self.reruns.tests.file_reads;
                    let found = super::testrun::ask_changed(&self.gh, tests, &self.ledger, &mut self.reruns.tests, &r.repo, r.run_id, &run);
                    if found == super::testrun::Changed::NotYet {
                        if r.wait_for_files(now(), self.reruns.tests.file_reads > before) {
                            hold = true;
                        } else {
                            r.blind = true;
                            self.ledger.edit(|l| l.fault(&r.repo, "changed-files-blind", "a run was decided without its changed files after the wait bound", now()));
                        }
                    }
                }
                if !hold && status == "completed" && conclusion != "success" && self.reruns.tests.red.get(&key).is_some_and(|v| v.iter().any(Option::is_some)) {
                    match super::green::covered(&self.gh, &self.reruns.tests, &key, *attempt) {
                        Ok(true) if conclusion == "failure" => {}
                        Err(e) if Gh::is_limit_wait(&e) => hold = true,
                        result => {
                            if let Err(e) = result { self.ledger.edit(|l| l.fault(&r.repo, "failed-jobs", &e, now())); }
                            for job in self.reruns.tests.red.entry(key.clone()).or_default().iter_mut().flatten() { job.complete = false; }
                        }
                    }
                }
                if !hold && (green || (pr && conclusion == "failure" && *attempt > 1)) {
                    let events = if green {
                        super::green::candidates(&self.gh, tests, &mut self.reruns.tests, &self.ledger, &r.repo, r.run_id, &run, *attempt).map(|(events, requests)| {
                            green_requests = requests;
                            events
                        })
                    } else {
                        let ctx = super::testrun::ctx_of(tests, &self.reruns.tests, &r.repo, r.run_id, &run, *attempt);
                        super::green::failures(&self.gh, &self.ledger, &r.repo, r.run_id, &ctx)
                    };
                    match events {
                        Ok(lines) => r.green_events = lines,
                        Err(e) if Gh::is_limit_wait(&e) => hold = true,
                        Err(e) => self.ledger.edit(|l| l.fault(&r.repo, "green-rerun", &e, now())),
                    }
                }
                if failed && !hold {
                    let mut jobs = self.reruns.tests.red.get(&key).map_or_else(Vec::new, Clone::clone);
                    if crate::flaky::Kind::of_event(run["event"].as_str().unwrap_or("")) == crate::flaky::Kind::PullRequest && jobs.iter().flatten().any(|j| !j.outside) {
                        match super::testrun::base_file(&self.gh, &mut self.reruns.tests, &r.repo, &run) {
                            Ok(file) => {
                                for j in jobs.iter_mut().flatten() {
                                    j.optout_jobs.clone_from(&file.no_rerun_jobs);
                                    j.optout_tests.clone_from(&file.no_rerun_tests);
                                }
                            }
                            Err(e) => {
                                self.ledger.edit(|l| l.fault(&r.repo, "base-config", &e, now()));
                                jobs.clear();
                            }
                        }
                    }
                    if !jobs.is_empty() {
                        flaky = excused(tests, &self.cfg.state_dir, &self.ledger, &self.reruns.tests, &r.repo, r.run_id, &run, *attempt, &jobs);
                    }
                }
            }
            let over = matches!(&look, Look::Run { status, .. } if status == "completed") && !matches!(r.next, outcome::Next::Again(_));
            let failing_secs = if r.failing_since == 0 { 0 } else { now().saturating_sub(r.failing_since) };
            let owes = owes_note(r.owed.is_some(), r.next, r.seen) && !r.known.is_null();
            let available = self.ledger.read(|l| l.remaining(tests, &r.repo, now()));
            facts.push(Facts { repo: r.repo.clone(), run_id: r.run_id, next: r.next, seen: r.seen, look, mend: mend_of(r, over), kept: Kept::Unknown, flaky, green: green_requests, available, hold, attempts: crate::flaky::attempts(tests), look_fails: r.look_fails, failing_secs, owes_note: owes, asked_ago: (r.asked_at != 0).then(|| now().saturating_sub(r.asked_at)) });
            runs.push(run);
        }
        (facts, runs)
    }

    /// Writes the note `state` on the run's pull requests; says what happened in the log.
    fn say(&self, r: &Rerun, run: &serde_json::Value, state: &note::State, event: Option<String>) -> Result<String, String> {
        let explain = &self.cfg.explain;
        let event = if r.green_events.is_empty() { event } else {
            Some(r.green_events.iter().map(String::as_str).chain(event.as_deref()).collect::<Vec<_>>().join(". "))
        };
        let said = note::net::post(&self.gh, &r.repo, run, state, event, Some(explain).filter(|e| crate::explain::on(e, &r.repo)), &self.ledger.read(|l| if self.cfg.tests.prevention_off(&r.repo) { Vec::new() } else { l.callouts_for(&r.repo, run["head_sha"].as_str().unwrap_or("")) }));
        match &said {
            Ok(to) if !to.is_empty() => log!("note repo={} run={} {to}", r.repo, r.run_id),
            Ok(_) if *state == note::State::Passed => {}
            Ok(_) => log!("note repo={} run={}: nothing written ({state:?}, conclusion {}, {} pull requests on the run)", r.repo, r.run_id, run["conclusion"].as_str().unwrap_or("none"), run["pull_requests"].as_array().map(|a| a.len()).unwrap_or(0)),
            Err(e) if crate::ratelimit::is_wait(e) => {}
            Err(e) => self.ledger.edit(|l| l.fault(&r.repo, "comment", e, now())),
        }
        said
    }

    /// Does what the plan says for one run. Returns whether the run stays on the list: a step that
    /// did not happen (a note that could not be written, a request that was not answered) stays
    /// owed and is done in a later round.
    fn carry_out(&mut self, r: &mut Rerun, act: Act, run: &serde_json::Value, round: &mut Round) -> bool {
        // What an earlier round could not write comes first.
        if let Some((state, event)) = r.owed.take() {
            let said = self.say(r, run, &state, event.clone());
            if let Some(t) = note::still_owed(r.tries, &said) {
                r.tries = t;
                r.owed = Some((state, event));
                return true;
            }
        }
        match act {
            Act::Green { requests, skipped } => {
                for index in skipped {
                    let name = self.reruns.tests.green[&(r.repo.clone(), r.run_id)][index].1.name();
                    r.green_events.push(format!("Rerun budget exhausted for {name}."));
                }
                if self.request_green(r, run, requests) { return true; }
                self.carry_out(r, Act::Say { state: note::State::Passed, log: None }, run, round)
            }
            Act::Keep => true,
            Act::Mending => {
                round.mending = true;
                true
            }
            Act::Forget => false,
            Act::GiveUp { log, say } => {
                log!("{log}");
                if say {
                    let why = "GitHub could not be asked about this run for a long time, so the pool stopped watching it; what its comment says last may be out of date".to_string();
                    let known = r.known.clone();
                    // Once, best effort: the lookups were failing, so this may fail as well.
                    let _ = self.say(r, &known, &note::State::Unwatched { why }, Some(format!("{}: stopped watching the run", fmt_iso(now()))));
                }
                false
            }
            // Asked and not answered: the question is asked again next round.
            Act::AskKept => true,
            Act::StartMend => {
                let (tx, rx) = mpsc::channel();
                let (cfg, repo) = (self.cfg.clone(), r.repo.clone());
                thread::spawn(crate::prog::inherit(move || {
                    let _ = tx.send(wsl::guest_forget(&cfg, &repo));
                }));
                r.mend = Some(rx);
                round.mending = true;
                true
            }
            Act::Say { state, log } => {
                if let Some(l) = log {
                    log!("{l}");
                }
                let event = matches!(state, note::State::Flaky { .. }).then(|| self.budget_words(&r.repo));
                // What passed after a retry goes to the comment as one more thing the pool did.
                let event = match (state != note::State::Again).then(|| self.passed_after_retry(&(r.repo.clone(), r.run_id), run["run_attempt"].as_u64().unwrap_or(1))).flatten() {
                    Some(w) => Some(format!("{} passed after a retry: {w}", event.map(|e| format!("{e} ")).unwrap_or_else(|| format!("{} ", fmt_iso(now()))))),
                    None => event,
                };
                if !r.comment_done {
                    let said = self.say(r, run, &state, blind_said(r, &state, event));
                    match note::still_owed(r.tries, &said) {
                        Some(t) => r.tries = t,
                        None => r.comment_done = true,
                    }
                }
                if !r.check_done && state != note::State::Again && run["head_sha"].is_string() {
                    let mut covered = None;
                    match self.write_tests_check(r, run, state == note::State::Passed, &mut covered) {
                        Ok(()) => {
                            r.check_done = true;
                            if let (note::State::Red, Some(words)) = (&state, covered) {
                                self.record_excuse(&r.repo, run, &words, false);
                            }
                        }
                        Err(e) if crate::ratelimit::is_wait(&e) => return true,
                        Err(e) => {
                            self.ledger.edit(|l| l.fault(&r.repo, "check-run", &e, now()));
                            return true;
                        }
                    }
                }
                !r.comment_done
            }
            Act::Mended { log, then } => {
                log!("{log}");
                r.next = outcome::Next::Again(outcome::Why::Kept);
                self.carry_out(r, *then, run, round)
            }
            Act::Excused { log, words, secs, then } => {
                log!("{log}");
                r.flaky = Some((words, secs));
                self.carry_out(r, *then, run, round)
            }
            Act::Rerun { why, attempt, event } => {
                // The request is on record before it is sent: a panic from here on keeps this entry, which says it was asked.
                r.asked_at = now();
                let sent = self.request(r, attempt, None, r.flaky.as_ref().map_or(0, |(_, s)| *s));
                if !is_waited_for(&sent) {
                    r.asked_at = 0;
                }
                match sent {
                    Ok((201, _)) => {
                        round.asked.push((r.repo.clone(), r.run_id));
                        let red = self.reruns.tests.failures(&(r.repo.clone(), r.run_id)).collect();
                        round.retried.push(((r.repo.clone(), r.run_id), attempt, red));
                        round.again_why.push(outcome::words(why));
                        log!("rerun repo={} run={} attempt={} because {}", r.repo, r.run_id, attempt + 1, outcome::words(why));
                        let state = match r.flaky.take() {
                            Some((words, secs)) if why == outcome::Why::Flaky => {
                                self.record_excuse(&r.repo, run, &words, true);
                                let key = (r.repo.clone(), r.run_id);
                                let count = self.reruns.tests.red.get(&key).map_or(1, |v| v.len().max(1));
                                round.notes.push((key, words.clone(), count));
                                self.ledger.edit(|l| l.spend(&r.repo, secs, now()));
                                note::State::Flaky { tests: words, again: true }
                            }
                            _ => note::State::Again,
                        };
                        // The run is run again: if its note cannot be written now it is written when it can.
                        let event = if why == outcome::Why::Flaky { format!("{event}. {}", self.budget_words(&r.repo)) } else { event };
                        let event = blind_said(r, &state, Some(event)).unwrap_or_default();
                        let said = self.say(r, run, &state, Some(event.clone()));
                        let key = (r.repo.clone(), r.run_id);
                        self.reruns.tests.red.remove(&key);
                        self.reruns.tests.failed_on.remove(&key);
                        r.next = outcome::Next::Again(why);
                        if let Some(t) = note::still_owed(r.tries, &said) {
                            r.tries = t;
                            r.owed = Some((state, Some(event)));
                            return true;
                        }
                    }
                    Ok((code, body)) => {
                        log!("rerun repo={} run={} refused: {code} {}", r.repo, r.run_id, String::from_utf8_lossy(&body).chars().take(120).collect::<String>());
                        r.flaky = None;
                        return self.carry_out(r, Act::Say { state: note::State::Red, log: None }, run, round);
                    }
                    Err(e) => {
                        // A wait for a limit is the same step owed, not a failure of it.
                        if !crate::ratelimit::is_wait(&e) {
                            self.ledger.edit(|l| l.fault(&r.repo, "rerun", &e, now()));
                            return self.carry_out(r, Act::Say { state: note::State::Red, log: None }, run, round);
                        }
                        return true;
                    }
                }
                false
            }
        }
    }

    /// Keeps `carry.txt` equal to what is running and waiting; a kill at any moment leaves the
    /// file of a moment ago.
    pub(super) fn save_carry(&mut self) {
        let jobs = &self.jobs;
        let text = self.reruns.carry_now(|runner| jobs.values().find(|j| j.name == runner).map(|j| (j.repo.clone(), j.runner_id)).unwrap_or_else(|| ("-".to_string(), 0)));
        if text != self.reruns.carry_saved {
            match crate::util::write_atomic(self.state_file("carry.txt"), text.as_bytes()) {
                Ok(()) => self.reruns.carry_saved = text,
                Err(e) => self.ledger.edit(|l| l.fault("*", "carry", &e.to_string(), now())),
            }
        }
    }

    /// At start: what the last run of the pool left unfinished. A run that had a job here when
    /// the pool went away is run again once GitHub has given the job up.
    pub(super) fn load_carry(&mut self) {
        let text = match std::fs::read_to_string(self.state_file("carry.txt")) {
            Ok(text) => text,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return,
            Err(e) => return self.ledger.edit(|l| l.fault("*", "carry", &e.to_string(), now())),
        };
        for (repo, run_id, again, seen, orphan, asked) in carried(&text) {
            log!("carried over: repo={repo} run={run_id} {}", again.map(|w| format!("to run again: {}", outcome::words(w))).unwrap_or_else(|| "to report".into()));
            // GitHub keeps a job "in progress" for as long as its runner is on record, and the
            // run cannot be run again before the job is over. The runner is gone: say so.
            if let (Some((scope, runner)), true) = (orphan, self.scale()) {
                let token = self.gh.token.get();
                thread::spawn(move || match scaleset::Client::new(&scope, &token).remove_runner(runner) {
                    Ok(()) => log!("carried over: removed the runner {runner} of {scope} that the stop left behind"),
                    Err(e) => log!("carried over: remove runner {runner} of {scope}: {e}"),
                });
            }
            let mut r = Rerun::new(repo, run_id, again.map(outcome::Next::Again).unwrap_or(outcome::Next::Back(outcome::Why::Failed)), seen);
            r.asked_at = asked;
            if let Some((source, at)) = self.ledger.read(|l| l.requested_attempt(&r.repo, run_id)) {
                if seen <= source {
                    r.seen = source;
                    r.asked_at = at;
                }
            }
            self.reruns.list.push(r);
        }
        self.reruns.carry_saved = text;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const AT: u64 = 1_800_000_000;

    #[test]
    fn only_planned_requests_reserve_the_shared_budget() {
        let red = Facts { available: 60, flaky: Flaky::Yes { words: "t".into(), secs: 30 }, ..facts(outcome::Next::Back(outcome::Why::Failed), "completed", "failure", 1, 1) };
        let green = Facts { available: 60, green: (0..2).map(|index| super::super::green::Request { id: index as u64, index, secs: 30 }).collect(), ..facts(outcome::Next::Passed, "completed", "success", 1, 1) };
        let acts = plan_round(&[Facts { hold: true, ..red.clone() }, red.clone(), green, red], AT);
        assert!(matches!(&acts[..], [Act::Keep, Act::Excused { .. }, Act::Green { requests, skipped }, Act::Say { state: note::State::Red, .. }] if requests.len() == 1 && requests[0].id == 0 && skipped == &[1]));
    }

    fn facts(next: outcome::Next, status: &str, conclusion: &str, attempt: u64, seen: u64) -> Facts {
        Facts { repo: "o/a".into(), run_id: 5, next, seen, look: Look::Run { status: status.into(), conclusion: conclusion.into(), attempt }, mend: Mend::None, kept: Kept::Unknown, flaky: Flaky::No, green: Vec::new(), available: u64::MAX, hold: false, attempts: 1, look_fails: 0, failing_secs: 0, owes_note: false, asked_ago: None }
    }

    fn plan(f: &Facts) -> Act {
        plan_round(std::slice::from_ref(f), AT).remove(0)
    }

    const LOST: outcome::Next = outcome::Next::Again(outcome::Why::Lost);

    #[test]
    fn a_run_whose_other_jobs_are_still_going_waits() {
        assert_eq!(plan(&facts(LOST, "in_progress", "", 1, 1)), Act::Keep);
        // Nothing to run again, and the run is not over: nothing to say yet either.
        assert_eq!(plan(&facts(outcome::Next::Back(outcome::Why::Failed), "in_progress", "", 1, 1)), Act::Keep);
        // GitHub did not answer: the run stays for the next round.
        let mut f = facts(LOST, "completed", "failure", 1, 1);
        f.look = Look::Failed("503".into());
        assert_eq!(plan(&f), Act::Keep);
    }

    #[test]
    fn a_run_someone_already_ran_again_or_that_is_gone_is_dropped() {
        assert_eq!(plan(&facts(LOST, "completed", "failure", 2, 1)), Act::Forget);
        let mut f = facts(LOST, "completed", "failure", 1, 1);
        f.look = Look::Gone("404 not found".into());
        assert_eq!(plan(&f), Act::Forget);
    }

    #[test]
    fn a_run_that_used_its_attempts_is_given_up_with_a_note_for_a_person() {
        let Act::Say { state, log } = plan(&facts(outcome::Next::Again(outcome::Why::Memory), "completed", "failure", outcome::MAX_ATTEMPTS, outcome::MAX_ATTEMPTS)) else { panic!("expected a note") };
        assert_eq!(state, note::State::Person { why: outcome::words(outcome::Why::Memory).to_string(), attempts: outcome::MAX_ATTEMPTS });
        assert!(log.unwrap().contains("given up after 3 attempts"));
    }

    #[test]
    fn a_failure_on_excused_tests_is_run_again_once_and_the_second_time_only_said() {
        let back = outcome::Next::Back(outcome::Why::Failed);
        let mut f = facts(back, "completed", "failure", 1, 1);
        f.flaky = Flaky::Yes { words: "known flaky: a::t".into(), secs: 90 };
        // The first attempt: the failed jobs run again, for the reason `Flaky`, and the run keeps the words and the cost.
        let Act::Excused { log, words, secs, then } = plan(&f) else { panic!("expected an excused run") };
        assert!(log.contains("next=Again(Flaky)") && log.contains("known flaky: a::t"));
        assert_eq!((words.as_str(), secs), ("known flaky: a::t", 90));
        assert!(matches!(*then, Act::Rerun { why: outcome::Why::Flaky, attempt: 1, .. }));
        // The second attempt failed on them again: it is said so, and the run is forgotten.
        let mut again = facts(back, "completed", "failure", 2, 1);
        again.flaky = f.flaky.clone();
        let Act::Say { state, log } = plan(&again) else { panic!("expected a note") };
        assert_eq!(state, note::State::Flaky { tests: "known flaky: a::t".into(), again: false });
        assert!(log.unwrap().contains("failed again on flaky tests only"));
        // Someone ran the run again meanwhile (GitHub counts a later attempt than the one seen): nothing is left to do.
        let mut other = facts(back, "completed", "failure", 1, 1);
        other.flaky = f.flaky.clone();
        other.seen = 0;
        assert!(matches!(plan(&other), Act::Excused { then, .. } if *then == Act::Forget));
    }

    #[test]
    fn the_settings_say_how_many_times_a_failure_on_excused_tests_is_run_again() {
        let back = outcome::Next::Back(outcome::Why::Failed);
        let flaky = Flaky::Yes { words: "new: a::t".into(), secs: 5 };
        let mut none = facts(back, "completed", "failure", 1, 1);
        none.flaky = flaky.clone();
        none.attempts = 0;
        assert!(matches!(plan(&none), Act::Say { state: note::State::Flaky { again: false, .. }, .. }), "rerun_attempts = 0: said at once, never run again");
        let mut two = facts(back, "completed", "failure", 2, 1);
        two.flaky = flaky.clone();
        two.attempts = 2;
        assert!(matches!(plan(&two), Act::Excused { .. }), "the second attempt failed too and two reruns are allowed");
        let mut three = facts(back, "completed", "failure", 3, 1);
        three.flaky = flaky;
        three.attempts = 2;
        assert!(matches!(plan(&three), Act::Say { .. }), "the third is the last");
    }

    #[test]
    fn excused_tests_change_nothing_for_a_run_that_is_not_failed_by_the_change_or_not_over() {
        let flaky = Flaky::Yes { words: "w".into(), secs: 1 };
        let mut over = facts(outcome::Next::Back(outcome::Why::Failed), "in_progress", "", 1, 1);
        over.flaky = flaky.clone();
        assert_eq!(plan(&over), Act::Keep);
        let mut green = facts(outcome::Next::Passed, "completed", "success", 1, 1);
        green.flaky = flaky.clone();
        assert!(matches!(plan(&green), Act::Say { state: note::State::Passed, .. }));
        let mut machine = facts(LOST, "completed", "failure", 1, 1);
        machine.flaky = flaky;
        assert!(matches!(plan(&machine), Act::Rerun { why: outcome::Why::Lost, .. }));
    }

    #[test]
    fn a_finished_run_with_a_reason_is_run_again_and_the_note_says_which_attempt() {
        let Act::Rerun { why, attempt, event } = plan(&facts(outcome::Next::Again(outcome::Why::DiskFull), "completed", "failure", 1, 1)) else { panic!("expected a rerun") };
        assert_eq!((why, attempt), (outcome::Why::DiskFull, 1));
        assert_eq!(event, format!("{} {}: run again (attempt 2)", fmt_iso(AT), outcome::words(outcome::Why::DiskFull)));
    }

    #[test]
    fn a_run_that_broke_on_kept_state_is_mended_once_and_then_run_again() {
        let back = outcome::Next::Back(outcome::Why::Failed);
        let mut f = facts(back, "completed", "failure", 1, 1);
        // The log has to be read first; only then is there something to decide.
        assert_eq!(plan(&f), Act::AskKept);
        f.kept = Kept::Yes;
        assert_eq!(plan(&f), Act::StartMend);
        f.mend = Mend::Running;
        assert_eq!(plan(&f), Act::Mending);
        // The removal freed something: the run goes again for that reason.
        f.mend = Mend::Done(Ok((2, 1)));
        let Act::Mended { log, then } = plan(&f) else { panic!("expected a mended run") };
        assert!(log.contains("removed what 2 slot(s) keep"));
        assert!(matches!(*then, Act::Rerun { why: outcome::Why::Kept, attempt: 1, .. }));
        // Nothing was kept in idle slots, or the removal failed: a person reads a red run.
        f.mend = Mend::Done(Ok((0, 3)));
        assert!(matches!(plan(&f), Act::Say { state: note::State::Red, log: Some(l) } if l.contains("3 in use")));
        f.mend = Mend::Done(Err("distro down".into()));
        assert!(matches!(plan(&f), Act::Say { state: note::State::Red, log: Some(l) } if l.contains("distro down")));
        // The log did not name kept files, the second attempt, or a green run: only the note.
        f.mend = Mend::None;
        f.kept = Kept::No;
        assert!(matches!(plan(&f), Act::Say { state: note::State::Red, log: None }));
        assert!(matches!(plan(&facts(back, "completed", "failure", 2, 2)), Act::Say { state: note::State::Red, log: None }));
        assert!(matches!(plan(&facts(outcome::Next::Passed, "completed", "success", 1, 1)), Act::Say { state: note::State::Passed, .. }));
    }

    #[test]
    fn the_queue_waits_for_a_run_from_its_job_ending_until_it_has_been_run_again() {
        let mut r = Reruns::new();
        r.runs.insert("runner-1".into(), (100, "O/A".into(), 5, "failed".into()));
        r.sync_held(100);
        let held = |r: &Reruns| r.held.lock().unwrap().clone();
        // A job GitHub reported failed, the slot not yet: the run is in flight.
        assert!(held(&r).contains(&("o/a".to_string(), 5)));
        // The slot ended without saying how: both sides have spoken, the run is to be run again.
        r.ends.insert("runner-1".into(), (101, None));
        r.settle("runner-1", false, 4000, 102);
        assert!(r.runs.is_empty() && r.ends.is_empty());
        assert_eq!(r.list.len(), 1);
        assert_eq!(r.list[0].next, outcome::Next::Again(outcome::Why::Lost));
        assert!(held(&r).contains(&("o/a".to_string(), 5)));
        // Asked GitHub to run it again: held a while longer, though the entry is gone.
        r.list.clear();
        r.asked.insert(("o/a".to_string(), 5), 102 + HELD_AFTER_SECS);
        r.sync_held(110);
        assert!(held(&r).contains(&("o/a".to_string(), 5)));
        r.sync_held(102 + HELD_AFTER_SECS);
        assert!(held(&r).is_empty());
    }

    #[test]
    fn a_job_one_side_never_answered_is_settled_late_and_the_worse_ending_of_a_run_wins() {
        let mut r = Reruns::new();
        r.runs.insert("a".into(), (10, "o/x".into(), 1, "failed".into()));
        r.runs.insert("b".into(), (10, "o/x".into(), 1, String::new()));
        r.ends.insert("c".into(), (10, None));
        let mut late = r.late(10 + SETTLE_SECS);
        late.sort();
        // `b` was only reported as started: it is still running, however long it takes.
        assert_eq!(late, ["a", "c"]);
        assert!(r.late(10 + SETTLE_SECS - 1).is_empty());
        // One run, two jobs: a failure of the change and a job the pool lost. The loss wins.
        r.runs.insert("d".into(), (10, "o/x".into(), 1, "failed".into()));
        r.ends.insert("a".into(), (11, Some(outcome::Slot::default())));
        r.settle("a", false, 4000, 20);
        assert_eq!(r.list[0].next, outcome::Next::Back(outcome::Why::Failed));
        r.settle("d", true, 4000, 20);
        assert_eq!(r.list.len(), 1);
        assert_eq!(r.list[0].next, outcome::Next::Again(outcome::Why::Lost));
    }

    #[test]
    fn what_was_running_when_the_pool_stopped_is_run_again_after_the_restart() {
        let running = vec![("o/a".to_string(), 11, ("o".to_string(), 7)), ("o/b".to_string(), 12, ("o".to_string(), 8))];
        // o/b 12 already has a decision; it is carried once, with that decision.
        let waiting = vec![("o/b".to_string(), 12, None, 2, 0), ("o/c".to_string(), 13, Some(outcome::Why::Memory), 1, 0)];
        let text = carry_text(&running, &waiting);
        assert_eq!(carried(&text), [("o/a".to_string(), 11, Some(outcome::Why::Stopped), 0, Some(("o".to_string(), 7)), 0), ("o/b".to_string(), 12, None, 2, None, 0), ("o/c".to_string(), 13, Some(outcome::Why::Memory), 1, None, 0)]);
        assert_eq!(carry_text(&[], &[]), "");
        // When GitHub was asked is kept with the run, and a file of the older form (no such word) reads as not asked.
        let asked = carry_text(&[], &[("o/c".to_string(), 13, Some(outcome::Why::Memory), 1, 1_800_000_123)]);
        assert_eq!(asked, "o/c 13 again:memory 1 asked=1800000123");
        assert_eq!(carried(&asked), [("o/c".to_string(), 13, Some(outcome::Why::Memory), 1, None, 1_800_000_123)]);
        assert_eq!(carried("o/c 13 again:memory 1\n")[0].5, 0);
        // Before the accounts were looked through, no scale set counts as left over.
        assert_eq!((may_sweep(false, false), may_sweep(false, true), may_sweep(true, false)), (false, true, true));
        // A job with no request id is still told from every other job.
        assert_eq!(job_key(7, "a"), 7);
        assert!(job_key(0, "a") < 0 && job_key(0, "a") != job_key(0, "b") && job_key(0, "a") == job_key(0, "a"));
        // A second look inside the gap waits for the rest of it; it is not lost.
        assert_eq!((replaced_wait(None, 100, 20), replaced_wait(Some(95), 100, 20), replaced_wait(Some(80), 100, 20)), (None, Some(15), None));
        assert!(carried("garbage\no/a x again 0\n").is_empty());
    }


    #[test]
    fn a_run_asked_for_before_a_restart_is_not_asked_for_again_inside_the_wait() {
        crate::supervisor::contain::install_hook();
        let (mut before, dir) = crate::supervisor::test_pool("asked-restart");
        let asked_at = now() - 30;
        let mut r = Rerun::new("o/a".into(), 5, outcome::Next::Again(outcome::Why::Lost), 1);
        r.asked_at = asked_at;
        before.reruns.list.push(r);
        before.save_carry();
        // The restart: another pool of the same state directory reads what the last one left (`carry.txt`).
        let mut after = Pool::new(before.cfg.clone(), before.conf.path.clone(), Arc::new(Gh::for_program("t".into(), "gh")));
        after.load_carry();
        assert_eq!(after.reruns.list.len(), 1);
        // Before: `asked_at` was not kept, so the run read as never asked and GitHub got the request a second time.
        assert_eq!(after.reruns.list[0].asked_at, asked_at);
        let asked_ago = (after.reruns.list[0].asked_at != 0).then(|| now().saturating_sub(after.reruns.list[0].asked_at));
        let mut f = facts(LOST, "completed", "failure", 1, 1);
        f.asked_ago = asked_ago;
        assert_eq!(plan(&f), Act::Keep, "asked 30 s ago: not asked again");
        f.asked_ago = Some(ASKED_WAIT_SECS);
        assert!(matches!(plan(&f), Act::Say { state: note::State::Red, .. }), "a restart cannot reissue a request after the wait");
        // A run that was never asked is carried as before.
        let mut never = Pool::new(before.cfg.clone(), before.conf.path.clone(), Arc::new(Gh::for_program("t".into(), "gh")));
        std::fs::write(never.state_file("carry.txt"), "o/b 6 again:lost 1\n").unwrap();
        never.load_carry();
        assert_eq!(never.reruns.list[0].asked_at, 0);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_queue_waits_for_a_run_the_pool_still_has_in_hand() {
        let r = |repo: &str, run: u64| (repo.to_string(), run);
        let asked: HashMap<(String, u64), u64> = [(r("o/c", 3), 130), (r("o/d", 4), 100)].into_iter().collect();
        let held = held_set(&[r("O/A", 1)], &[r("o/b", 2)], &asked, 100);
        // A job not settled yet, a run to be run again, a run GitHub was just asked to run again.
        assert!(held.contains(&r("o/a", 1)) && held.contains(&r("o/b", 2)) && held.contains(&r("o/c", 3)));
        // Asked long enough ago: GitHub's list has caught up, the run speaks for itself again.
        assert!(!held.contains(&r("o/d", 4)));
        assert_eq!(held.len(), 3);
        assert!(held_set(&[], &[], &HashMap::new(), 0).is_empty());
    }


    fn test_pool(tag: &str) -> (Pool, std::path::PathBuf) {
        let dir = std::env::temp_dir().join(format!("cipool-rerun-{tag}-{}-{}", std::process::id(), crate::util::now_ms()));
        std::fs::create_dir_all(&dir).unwrap();
        let mut cfg = crate::config::parse(crate::config::SAMPLE).unwrap();
        cfg.state_dir = dir.to_string_lossy().into_owned();
        (Pool::new(cfg, dir.join("ci-pool.toml").to_string_lossy().into_owned(), Arc::new(Gh::for_program("t".into(), "gh"))), dir)
    }

    #[test]
    fn a_step_the_limit_refused_stays_owed_and_is_done_when_the_wait_is_over() {
        let (mut pool, dir) = test_pool("owed");
        let run = serde_json::json!({"id": 5, "conclusion": "failure", "html_url": "u", "head_sha": "", "pull_requests": [{"number": 4}], "repository": {"private": false}});
        let mut round = Round::default();
        let mk = || Rerun::new("o/a".into(), 5, outcome::Next::Back(outcome::Why::Failed), 1);
        pool.gh.hold_rest_for_test(1800);
        // A red note needs the failed jobs: the gate refuses, and the run is kept, not forgotten with nothing said.
        let mut r = mk();
        assert!(pool.carry_out(&mut r, Act::Say { state: note::State::Red, log: None }, &run, &mut round), "before: the run was dropped here and nothing was ever written");
        assert_eq!(r.tries, 0, "a wait is not a failure of the step");
        // Run again: refused too, kept, nothing asked of GitHub, nothing held for the queue.
        let mut r = mk();
        assert!(pool.carry_out(&mut r, Act::Rerun { why: outcome::Why::Lost, attempt: 1, event: "e".into() }, &run, &mut round));
        assert!(round.asked.is_empty() && round.again_why.is_empty());
        // The question whether a log names kept files is no answer either.
        assert_eq!(kept_from(&note::net::broke_on_kept_state(&pool.gh, "o/a", 5), &mut r.tries, "o/a", 5), Kept::Unknown, "before: an error was read as 'no' and the run ended as the change's fault");
        // An owed note stays owed while the limit holds, and the act waits behind it.
        let mut r = mk();
        r.owed = Some((note::State::Again, Some("e".into())));
        assert!(pool.carry_out(&mut r, Act::Forget, &run, &mut round));
        assert!(r.owed.is_some());
        // A note that needs no request is done at once (a passed run without a comment).
        let quiet = serde_json::json!({"id": 5, "conclusion": "success", "pull_requests": []});
        let mut r = mk();
        assert!(!pool.carry_out(&mut r, Act::Say { state: note::State::Passed, log: None }, &quiet, &mut round));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn a_read_that_failed_is_not_an_answer_about_kept_state_until_the_tries_are_used() {
        let mut tries = 0;
        let fail = Err::<bool, String>("GET /repos/o/a/actions/jobs/1/logs: 502".into());
        for _ in 0..note::SAY_TRIES - 1 {
            assert_eq!(kept_from(&fail, &mut tries, "o/a", 5), Kept::Unknown);
        }
        assert_eq!(kept_from(&fail, &mut tries, "o/a", 5), Kept::No, "given up, said in the log");
        let mut t = 0;
        assert_eq!(kept_from(&Err(crate::ratelimit::wait_error("2026-12-15T10:00:00Z")), &mut t, "o/a", 5), Kept::Unknown);
        assert_eq!((t, kept_from(&Ok(true), &mut t, "o/a", 5), kept_from(&Ok(false), &mut t, "o/a", 5)), (0, Kept::Yes, Kept::No));
    }

    #[test]
    fn a_run_whose_lookup_keeps_failing_is_given_up_with_a_word_where_one_is_owed() {
        // Before: `Look::Failed` was `Keep` for ever: asked about every minute, carried over every restart.
        assert!(!lookup_exhausted(0, 0) && !lookup_exhausted(19, 7 * 3600), "too few rounds in a row");
        assert!(!lookup_exhausted(20, 6 * 3600 - 1) && lookup_exhausted(20, 6 * 3600), "20 rounds over six hours");
        assert!(!lookup_exhausted(3, 24 * 3600 - 1) && lookup_exhausted(3, 24 * 3600), "a day with few rounds (the rest waited for a limit)");
        assert!(!lookup_exhausted(0, 30 * 3600), "no failed round, nothing to give up on");
        let mut f = facts(outcome::Next::Back(outcome::Why::Failed), "completed", "failure", 1, 1);
        f.look = Look::Failed("GET /repos/o/a/actions/runs/5: 503".into());
        f.owes_note = true;
        assert_eq!(plan_round(&[f.clone()], 0), vec![Act::Keep], "a failing lookup is waited out");
        f.look_fails = 25;
        f.failing_secs = 7 * 3600;
        let Act::GiveUp { log, say } = plan_one(&f, 0) else { panic!("expected a give up") };
        assert!(say && log.contains("o/a") && log.contains("run=5") && log.contains("25 rounds over 7 h") && log.contains("503"), "{log}");
        f.owes_note = false;
        assert!(matches!(plan_one(&f, 0), Act::GiveUp { say: false, .. }), "no word on a pull request that was never told anything");
        // A run that is gone (404) is forgotten as before; one that answers is judged by its state, not by old failures.
        f.look = Look::Gone("404".into());
        assert_eq!(plan_one(&f, 0), Act::Forget);
        f.look = Look::Run { status: "completed".into(), conclusion: "success".into(), attempt: 1 };
        assert!(matches!(plan_one(&f, 0), Act::Say { state: note::State::Passed, .. }));
        // Who is owed a word.
        assert!(owes_note(true, outcome::Next::Passed, 1) && owes_note(false, outcome::Next::Again(outcome::Why::Lost), 1) && owes_note(false, outcome::Next::Back(outcome::Why::Failed), 2));
        assert!(!owes_note(false, outcome::Next::Back(outcome::Why::Failed), 1));
        // What is kept of a run to write on its pull requests.
        let run = serde_json::json!({"id": 5, "html_url": "https://x/r/5", "head_sha": "abc", "pull_requests": [{"number": 7, "url": "u", "head": {"ref": "b"}}], "repository": {"private": true, "name": "a"}, "jobs_url": "big"});
        let t = trim_run(&run);
        assert_eq!((t["id"].as_u64(), t["pull_requests"][0]["number"].as_u64(), t["repository"]["private"].as_bool(), t["head_sha"].as_str()), (Some(5), Some(7), Some(true), Some("abc")));
        assert!(t.get("jobs_url").is_none() && t["pull_requests"][0].get("head").is_none());
    }

    #[test]
    fn a_run_that_was_asked_to_run_again_is_not_asked_again_while_its_request_may_still_be_on_its_way() {
        let failed = |asked_ago: Option<u64>, attempt: u64| Facts { asked_ago, ..facts(outcome::Next::Again(outcome::Why::Lost), "completed", "failure", attempt, 1) };
        assert!(matches!(plan(&failed(None, 1)), Act::Rerun { .. }), "never asked: asked");
        // Before: a round that panicked after GitHub took the request sent it again at its next look, if the lists still showed the old attempt.
        assert_eq!(plan(&failed(Some(5), 1)), Act::Keep, "asked 5 s ago, and the run still reads as failed at its old attempt: wait for the lists");
        assert_eq!(plan(&failed(Some(ASKED_WAIT_SECS - 1), 1)), Act::Keep);
        for age in [ASKED_WAIT_SECS, ASKED_WAIT_SECS + 1] {
            assert!(matches!(plan(&failed(Some(age), 1)), Act::Say { state: note::State::Red, .. }), "a slow response never reauthorizes the same attempt");
        }
        assert_eq!(plan(&failed(Some(5), 2)), Act::Forget, "the attempt moved: it runs again, nothing to ask");
    }

    #[test]
    fn the_request_to_run_a_run_again_is_on_record_and_a_request_that_did_not_go_is_not_waited_for() {
        let (mut pool, dir) = {
            let dir = std::env::temp_dir().join(format!("cipool-asked-{}-{}", std::process::id(), crate::util::now_ms()));
            std::fs::create_dir_all(&dir).unwrap();
            let mut cfg = crate::config::parse(crate::config::SAMPLE).unwrap();
            cfg.state_dir = dir.to_string_lossy().into_owned();
            let gh = Gh::for_program("t".into(), "gh");
            gh.hold_every_request();
            (Pool::new(cfg, dir.join("ci-pool.toml").to_string_lossy().into_owned(), Arc::new(gh)), dir)
        };
        let mut r = Rerun::new("o/a".into(), 5, outcome::Next::Again(outcome::Why::Lost), 1);
        let mut round = Round::default();
        // Held back by a limit: the request did not leave, so nothing is on record as asked.
        assert!(pool.carry_out(&mut r, Act::Rerun { why: outcome::Why::Lost, attempt: 1, event: "e".into() }, &serde_json::Value::Null, &mut round));
        assert_eq!(r.asked_at, 0);
        // What GitHub answered decides whether a repeat waits: only the request it took.
        assert!(is_waited_for(&Ok((201, Vec::new()))));
        assert!(!is_waited_for(&Ok((403, b"forbidden".to_vec()))) && !is_waited_for(&Ok((409, Vec::new()))), "a refusal is a request that was not taken");
        assert!(!is_waited_for(&Err("connection reset".into())), "no answer: not known to have been taken");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn one_run_that_panics_is_kept_for_a_few_rounds_and_does_not_take_the_others_with_it() {
        install_hook();
        let mk = |id| Rerun::new("o/a".into(), id, outcome::Next::Back(outcome::Why::Failed), 1);
        let mut round = 0;
        let (kept, panics) = act_each(vec![mk(1), mk(2), mk(3), mk(4)], |r, i| {
            round += 1;
            match i {
                1 => panic!("run {} has no jobs", r.run_id),
                2 => false,
                _ => true,
            }
        });
        // Before: `rerun_due` took the list out of the pool and a panic in the third run lost every run.
        assert_eq!((round, kept.iter().map(|r| (r.run_id, r.tries)).collect::<Vec<_>>()), (4, vec![(1, 0), (2, 1), (4, 0)]), "the one that was done with is gone, the one that panicked stays with a try used");
        assert_eq!(panics.len(), 1);
        assert_eq!((panics[0].0.as_str(), panics[0].1, panics[0].2.message.as_str()), ("o/a", 2, "run 2 has no jobs"));
        // A run that panics every round is let go after SAY_TRIES rounds.
        let mut list = vec![mk(9)];
        let mut rounds = 0;
        while !list.is_empty() {
            list = act_each(list, |_, _| panic!("again")).0;
            rounds += 1;
            assert!(rounds <= note::SAY_TRIES, "never let go");
        }
        assert_eq!(rounds, note::SAY_TRIES);
    }
}
