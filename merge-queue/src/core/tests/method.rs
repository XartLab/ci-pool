//! Landing by merge methods that rebase, the test branch pushed to by someone else, a commit
//! pushed just before the landing, and a base that moves while `reset_on_external_merge` is off.
use super::*;

/// `Fake`, plus what a hub that rebases and watches its test branch says.
#[derive(Default)]
struct Hub2 {
    inner: Fake,
    /// What a build does to these pull requests' branches: rebased to a new head, or not.
    rebase: HashMap<u64, Rebase>,
    /// Pull requests whose branch was rebased: `ready` lists them at their new head.
    moved: HashMap<u64, String>,
    told: Vec<(u64, Rebase)>,
    test_tip: Option<String>,
    landed: Vec<(Vec<Pr>, String)>,
    /// (ready call, pull request): on that call of `ready`, the pull request gets a new commit.
    push_on_call: Option<(u32, u64)>,
    ready_calls: u32,
    /// (look by number, pull request): on that call of `fresh`, the pull request gets a new commit.
    push_on_fresh: Option<(u32, u64)>,
    fresh_calls: u32,
}

impl Hub for Hub2 {
    fn base_branch(&self) -> String {
        self.inner.base_branch()
    }
    fn queue_label(&self) -> String {
        self.inner.queue_label()
    }
    /// What the fake holds now, a rebased branch at its new head.
    fn fresh(&mut self, numbers: &[u64]) -> Result<Vec<Labelled>, String> {
        self.fresh_calls += 1;
        if let Some((_, n)) = self.push_on_fresh.filter(|(c, _)| *c == self.fresh_calls) {
            self.moved.remove(&n);
            self.inner.pushed.insert(n);
        }
        let now = self.inner.fresh(numbers)?;
        Ok(now.into_iter().map(|f| match self.moved.get(&f.number) {
            Some(h) if !self.inner.pushed.contains(&f.number) => Labelled { head: h.clone(), ..f },
            _ => f,
        }).collect())
    }
    fn ready(&mut self) -> Result<Vec<Pr>, String> {
        self.ready_calls += 1;
        if let Some((_, n)) = self.push_on_call.filter(|(c, _)| *c == self.ready_calls) {
            self.moved.remove(&n);
            self.inner.pushed.insert(n);
        }
        Ok(self.inner.ready()?.into_iter().map(|p| match self.moved.get(&p.number) {
            Some(h) if !self.inner.pushed.contains(&p.number) => Pr { head_sha: h.clone(), ..p },
            _ => p,
        }).collect())
    }
    fn checks(&mut self, sha: &str) -> Result<Verdict, String> {
        self.inner.checks(sha)
    }
    fn runs(&mut self, sha: &str) -> Result<Verdict, String> {
        self.inner.runs(sha)
    }
    fn going(&mut self, sha: &str) -> Result<bool, String> {
        self.inner.going(sha)
    }
    fn base_sha(&mut self) -> Result<String, String> {
        self.inner.base_sha()
    }
    fn tree(&mut self, sha: &str) -> Result<String, String> {
        match sha.strip_prefix('r') {
            Some(n) => Ok(format!("t-rebased-{n}")),
            None => self.inner.tree(sha),
        }
    }
    fn build(&mut self, base: &str, prs: &[Pr]) -> Result<(String, Vec<u64>), String> {
        let mut keep = Vec::new();
        for p in prs {
            match self.rebase.get(&p.number).cloned() {
                Some(Rebase::Head(h)) => {
                    self.moved.insert(p.number, h.clone());
                    self.told.push((p.number, Rebase::Head(h)));
                    keep.push(p.clone());
                }
                Some(r) => self.told.push((p.number, r)),
                None => keep.push(p.clone()),
            }
        }
        self.inner.build(base, &keep)
    }
    fn rebased(&mut self) -> Vec<(u64, Rebase)> {
        std::mem::take(&mut self.told)
    }
    fn test_tip(&mut self, _slot: usize) -> Result<Option<String>, String> {
        Ok(self.test_tip.clone())
    }
    fn landed(&mut self, members: &[Pr], tip: &str) {
        self.landed.push((members.to_vec(), tip.to_string()));
    }
    fn start_test(&mut self, sha: &str, slot: usize) -> Result<(), String> {
        self.inner.start_test(sha, slot)
    }
    fn fast_forward(&mut self, sha: &str, token: MoveToken) -> Result<bool, String> {
        self.inner.fast_forward(sha, token)
    }
    fn conflicts_with_base(&mut self, base: &str, pr: &Pr) -> Result<bool, String> {
        self.inner.conflicts_with_base(base, pr)
    }
    fn eject(&mut self, pr: u64, why: &str) -> Result<(), String> {
        self.inner.eject(pr, why)
    }
    fn show(&mut self, pr: u64, state: &str, text: &str) {
        self.inner.show(pr, state, text)
    }
    fn retry(&mut self, sha: &str) -> Result<bool, String> {
        self.inner.retry(sha)
    }
    fn call_off(&mut self, sha: &str) -> Result<(), String> {
        self.inner.call_off(sha)
    }
}

fn hub(ready: &[u64]) -> Hub2 {
    Hub2 { inner: Fake::new(ready), ..Hub2::default() }
}

#[test]
fn a_rebased_pull_request_is_tested_and_lands_at_its_new_head() {
    let mut h = hub(&[5]);
    h.rebase.insert(5, Rebase::Head("r5".into()));
    let mut s = State::default();
    assert_eq!(step(&mut s, &mut h, &LIM, 0).unwrap(), Did::Started(vec![5]));
    assert_eq!(s.cur.as_ref().unwrap().heads, ["r5"]);
    // Its own branch now has the new head: that is not a new commit of its author's.
    assert_eq!(step(&mut s, &mut h, &LIM, 1).unwrap(), Did::Merged(vec![5]));
    assert_eq!(h.landed, [(vec![Pr { number: 5, head_sha: "r5".into() }], Fake::sha(&[5]))]);
    assert!(h.inner.called_off.is_empty());
}

/// The merge methods that rebase land one pull request a batch.
const ONE: Limits = Limits { batch_max: 1, timeout_secs: 3600, no_ci_secs: 600, skip_identical: true, reuse_red: true, retries: 0, backoff: Backoff::TODAY, reset_on_external_merge: true, told: 25, rules: Vec::new(), max_interruptions: 2, plan: crate::core::Plan::TODAY };
const CONFLICT: &str = "GitHub would not rebase it onto main: merge conflict";

#[test]
fn a_pull_request_github_would_not_rebase_waits_behind_the_others_and_leaves_after_three_tries() {
    let mut h = hub(&[5, 6]);
    h.rebase.insert(5, Rebase::Refused(CONFLICT.into()));
    let mut s = State::default();
    // Refused: it stays queued with GitHub's reason shown, and the next one goes on.
    assert_eq!(step(&mut s, &mut h, &ONE, 0).unwrap(), Did::Idle);
    assert!(h.inner.ejected.is_empty());
    assert!(h.inner.shown.iter().any(|(n, _, w)| *n == 5 && w.starts_with(CONFLICT) && w.contains("tried 1 of 3 times")), "{:?}", h.inner.shown);
    assert_eq!(step(&mut s, &mut h, &ONE, 1).unwrap(), Did::Started(vec![6]));
    assert_eq!(step(&mut s, &mut h, &ONE, 2).unwrap(), Did::Merged(vec![6]));
    // Tried again once the others went; the third refusal takes it out with a sentence that says so.
    assert_eq!(step(&mut s, &mut h, &ONE, 3).unwrap(), Did::Idle);
    assert!(h.inner.ejected.is_empty());
    assert_eq!(step(&mut s, &mut h, &ONE, 4).unwrap(), Did::Idle);
    let [(5, why)] = h.inner.ejected.as_slice() else { panic!("{:?}", h.inner.ejected) };
    assert!(why.starts_with(CONFLICT) && why.contains("tried 3 times"), "{why}");
}

#[test]
fn a_new_commit_or_leaving_the_queue_starts_the_tries_again() {
    let mut h = hub(&[5]);
    h.rebase.insert(5, Rebase::Refused(CONFLICT.into()));
    let mut s = State::default();
    let mut t = 0;
    let mut tries = |h: &mut Hub2, s: &mut State, n: u32| {
        for _ in 0..n {
            step(s, h, &ONE, t).unwrap();
            t += 1;
        }
    };
    tries(&mut h, &mut s, 2);
    h.inner.pushed.insert(5);
    tries(&mut h, &mut s, 2);
    assert!(h.inner.ejected.is_empty(), "a new commit counts from one again");
    h.inner.ready.clear();
    tries(&mut h, &mut s, 1);
    h.inner.ready.push(5);
    tries(&mut h, &mut s, 2);
    assert!(h.inner.ejected.is_empty(), "leaving the queue forgets the tries");
    tries(&mut h, &mut s, 1);
    assert_eq!(h.inner.ejected.len(), 1);
}

#[test]
fn a_rebase_github_gave_no_answer_about_is_no_try_and_waits_behind_the_others() {
    const NO_ANSWER: &str = "GitHub gave no answer about rebasing it onto main: 502";
    let mut h = hub(&[5, 6]);
    h.rebase.insert(5, Rebase::Later(NO_ANSWER.into()));
    let mut s = State::default();
    // No answer: not built, the next one goes on, and it waits 60 s.
    assert_eq!(step(&mut s, &mut h, &ONE, 0).unwrap(), Did::Idle);
    assert!(h.inner.shown.iter().any(|(n, _, w)| *n == 5 && w.starts_with(NO_ANSWER) && w.contains("not a try") && w.contains("in 60s")), "{:?}", h.inner.shown);
    assert_eq!(step(&mut s, &mut h, &ONE, 1).unwrap(), Did::Started(vec![6]));
    assert_eq!(step(&mut s, &mut h, &ONE, 2).unwrap(), Did::Merged(vec![6]));
    let Did::Held(held) = step(&mut s, &mut h, &ONE, 59).unwrap() else { panic!("it waits until 60") };
    assert_eq!(held.iter().map(|x| x.0).collect::<Vec<_>>(), [5]);
    // Each time GitHub gives no answer the wait doubles, up to its cap, and nothing counts.
    let mut t = 60;
    for wait in [120, 240, 480, 900, 900] {
        assert_eq!(step(&mut s, &mut h, &ONE, t).unwrap(), Did::Idle, "at {t}");
        assert_eq!((s.unrebased[&5].tries, s.unrebased[&5].until), (0, t + wait));
        t += wait;
    }
    assert!(h.inner.ejected.is_empty());
    // GitHub's own refusals count, and no answer in between neither counts nor forgets them.
    for (r, tries) in [(Rebase::Refused(CONFLICT.into()), 1), (Rebase::Later(NO_ANSWER.into()), 1), (Rebase::Refused(CONFLICT.into()), 2)] {
        h.rebase.insert(5, r);
        step(&mut s, &mut h, &ONE, t).unwrap();
        assert_eq!(s.unrebased[&5].tries, tries);
        t += 900;
    }
    assert!(h.inner.ejected.is_empty());
    step(&mut s, &mut h, &ONE, t).unwrap();
    let [(5, why)] = h.inner.ejected.as_slice() else { panic!("{:?}", h.inner.ejected) };
    assert!(why.starts_with(CONFLICT) && why.contains("tried 3 times"), "{why}");
}

#[test]
fn a_batch_holds_no_more_than_batch_max_even_from_an_earlier_split() {
    let mut h = hub(&[1, 2, 3]);
    let mut s = State { pending: [Part::of(vec![1, 2, 3])].into(), ..State::default() };
    assert_eq!(step(&mut s, &mut h, &ONE, 0).unwrap(), Did::Started(vec![1]));
}

#[test]
fn someone_pushing_to_the_test_branch_fails_the_batch_and_takes_every_member_out() {
    let mut h = hub(&[1, 2]);
    let mut s = State::default();
    assert_eq!(step(&mut s, &mut h, &LIM, 0).unwrap(), Did::Started(vec![1, 2]));
    let tip = s.cur.as_ref().unwrap().tip.clone();
    h.test_tip = Some(tip.clone());
    assert_eq!(step(&mut s, &mut h, &LIM, 1).unwrap(), Did::Merged(vec![1, 2]));
    let mut h = hub(&[1, 2]);
    let mut s = State::default();
    step(&mut s, &mut h, &LIM, 0).unwrap();
    h.test_tip = Some("0ther0000sha".into());
    let Did::Dropped(prs, why) = step(&mut s, &mut h, &LIM, 1).unwrap() else { panic!() };
    assert_eq!(prs, [1, 2]);
    assert!(why.starts_with("someone else pushed 0ther000 to the merge queue's test branch"), "{why}");
    assert_eq!(h.inner.ejected.iter().map(|e| e.0).collect::<Vec<_>>(), [1, 2]);
    assert_eq!(h.inner.called_off, [tip]);
    assert!(s.cur.is_none() && h.inner.base.is_empty());
}

#[test]
fn a_replaced_test_branch_ejects_one_member_per_slot_even_across_restart() {
    let lim = Limits { told: 1, ..LIM };
    let mut h = hub(&[1, 2, 3]);
    let mut s = State::default();
    assert_eq!(step(&mut s, &mut h, &lim, 0).unwrap(), Did::Started(vec![1, 2, 3]));
    h.test_tip = Some("unexpected".into());
    step(&mut s, &mut h, &lim, 1).unwrap();
    assert_eq!(h.inner.eject_asked, [1]);
    let mut back = serde_json::from_str(&serde_json::to_string(&s).unwrap()).unwrap();
    h.inner.pushed.insert(3);
    step(&mut back, &mut h, &lim, 2).unwrap();
    assert_eq!(h.inner.eject_asked, [1, 2]);
    assert!(back.expulsions.is_empty() && h.inner.base.is_empty());
}

#[test]
fn a_commit_pushed_just_before_the_landing_stops_it_and_the_rest_goes_on() {
    let mut h = hub(&[1, 2]);
    let mut s = State::default();
    assert_eq!(step(&mut s, &mut h, &LIM, 0).unwrap(), Did::Started(vec![1, 2]));
    // The second look by number (the first was the batch's start) is the landing's, just before
    // the base would move.
    h.push_on_fresh = Some((2, 1));
    assert_eq!(step(&mut s, &mut h, &LIM, 1).unwrap(), Did::CalledOff(vec![2], vec![1]));
    assert_eq!((h.inner.ff_calls, h.inner.base.len()), (0, 0));
    assert_eq!(s.pending.front().map(|p| p.prs.clone()), Some(vec![2]), "the rest is queued again");
    // A commit the pass's own listing shows stops it the same way, before any look by number.
    let mut h = hub(&[1, 2]);
    let mut s = State::default();
    assert_eq!(step(&mut s, &mut h, &LIM, 0).unwrap(), Did::Started(vec![1, 2]));
    h.push_on_call = Some((2, 1));
    assert_eq!(step(&mut s, &mut h, &LIM, 1).unwrap(), Did::CalledOff(vec![2], vec![1]));
    assert_eq!((h.inner.ff_calls, h.inner.base.len(), h.fresh_calls), (0, 0, 1));
}

#[test]
fn with_reset_on_external_merge_off_a_moved_base_lets_the_runs_go_on() {
    for reset in [true, false] {
        let lim = Limits { reset_on_external_merge: reset, ..LIM };
        let mut h = Fake::new(&[1]);
        let mut s = State::default();
        assert_eq!(step(&mut s, &mut h, &lim, 0).unwrap(), Did::Started(vec![1]));
        let tip = s.cur.as_ref().unwrap().tip.clone();
        h.base.push(900);
        h.base_moves_once = true;
        assert_eq!(step(&mut s, &mut h, &lim, 1).unwrap(), Did::Rebuild(vec![1]));
        // Off: the green answer was read, and only the refused fast-forward sent it back.
        assert_eq!((h.called_off.clone(), h.ff_calls), if reset { (vec![tip], 0) } else { (vec![], 1) });
    }
}
