//! What a squash landing leaves to do (`owe`): written down before the base moves, finished after,
//! kept out of every batch until done, tried again with a growing wait.
use super::*;

/// `Fake` under the squash method: a landed pull request stays open until `finish` closes it.
#[derive(Default)]
struct Squash {
    inner: Fake,
    closed: HashSet<u64>,
    /// Pull requests whose close GitHub refuses.
    refused: HashSet<u64>,
    finishes: Vec<u64>,
    builds: Vec<Vec<u64>>,
    /// The state as `keep` last wrote it, and as it was when the base was moved.
    kept: Option<State>,
    kept_at_move: Option<State>,
    keep_fails: bool,
    dry: bool,
    after_get: Option<(Rules, u64)>,
    after_save: Option<(Rules, u64)>,
    saved: Vec<Vec<Closing>>,
}

impl Hub for Squash {
    fn base_branch(&self) -> String {
        self.inner.base_branch()
    }
    fn queue_label(&self) -> String {
        self.inner.queue_label()
    }
    /// What the fake holds now; a pull request the queue closed is closed.
    fn fresh(&mut self, numbers: &[u64]) -> Result<Vec<Labelled>, String> {
        let now = self.inner.fresh(numbers)?;
        Ok(now.into_iter().map(|f| if self.closed.contains(&f.number) { Labelled { state: PrState::Closed, ..f } } else { f }).collect())
    }
    fn ready(&mut self) -> Result<Vec<Pr>, String> {
        Ok(self.inner.ready.iter().filter(|n| !self.closed.contains(n)).map(|n| Pr { number: *n, head_sha: format!("h{n}") }).collect())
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
        self.inner.tree(sha)
    }
    fn build(&mut self, base: &str, prs: &[Pr]) -> Result<(String, Vec<u64>), String> {
        self.builds.push(prs.iter().map(|p| p.number).collect());
        self.inner.build(base, prs)
    }
    fn start_test(&mut self, sha: &str, slot: usize) -> Result<(), String> {
        self.inner.start_test(sha, slot)
    }
    fn fast_forward(&mut self, sha: &str, token: MoveToken) -> Result<bool, String> {
        self.kept_at_move = self.kept.clone();
        self.inner.fast_forward(sha, token)
    }
    fn writes(&self) -> bool {
        !self.dry
    }
    fn eject(&mut self, pr: u64, why: &str) -> Result<(), String> {
        self.inner.eject(pr, why)
    }
    fn retry(&mut self, sha: &str) -> Result<bool, String> {
        self.inner.retry(sha)
    }
    fn call_off(&mut self, sha: &str) -> Result<(), String> {
        self.inner.call_off(sha)
    }
    fn owes(&mut self, members: &[Pr], _tip: &str) -> Result<Vec<(u64, String)>, String> {
        if let Some(read) = self.after_get.take() {
            self.inner.later = Some(Ok(read));
        }
        Ok(members.iter().map(|p| (p.number, format!("s{}", p.number))).collect())
    }
    fn rules_now(&mut self) -> Result<Option<(Rules, u64)>, String> {
        Hub::rules_now(&mut self.inner)
    }
    fn facts(&mut self, prs: &[Pr]) -> Result<BTreeMap<u64, Facts>, String> {
        Hub::facts(&mut self.inner, prs)
    }
    fn contains(&mut self, _tip: &str, commit: &str) -> Result<bool, String> {
        Ok(commit[1..].parse::<u64>().is_ok_and(|n| self.inner.base.contains(&n)))
    }
    fn finish(&mut self, pr: &Pr, _commit: &str) -> Result<(), String> {
        self.finishes.push(pr.number);
        if self.refused.contains(&pr.number) {
            return Err(format!("close #{}: 403 (the token needs pull requests: write)", pr.number));
        }
        self.closed.insert(pr.number);
        Ok(())
    }
    fn checkpoint(&mut self, state: &State) -> Result<(), String> {
        if self.keep_fails {
            return Err("disk full".into());
        }
        self.kept = Some(state.clone());
        self.saved.push(state.closing.clone());
        if let Some(read) = self.after_save.take() {
            self.inner.later = Some(Ok(read));
        }
        Ok(())
    }
}

fn hub(ready: &[u64]) -> Squash {
    Squash { inner: Fake::new(ready), ..Squash::default() }
}

fn closing(n: u64, landing: bool) -> Closing {
    Closing { number: n, head: format!("h{n}"), commit: format!("s{n}"), landing, tries: 0, why: String::new(), next: 0, since: 0 }
}

#[test]
fn squash_rechecks_the_exclusive_window_after_reading_commits() {
    let set = toml::from_str("[[schedule]]\nname = 'work'\nhours = '09:00-17:00'\ntimezone = 'UTC'").unwrap();
    let work = rules::rules_for(&set, &rules::Book::default(), "o/r", "main").unwrap();
    let end = crate::schedule::parse_instant("2026-12-21T17:00:00Z", &crate::schedule::Zone::UTC).unwrap();
    let mut h = hub(&[1]);
    let old = Closing { next: end + 60, ..closing(7, false) };
    let mut s = State { closing: vec![old.clone()], ..State::default() };
    assert_eq!(step(&mut s, &mut h, &LIM, end - 2).unwrap(), Did::Started(vec![1]));
    h.inner.later = Some(Ok((work.clone(), end - 1)));
    h.after_get = Some((work, end));
    let did = step(&mut s, &mut h, &LIM, end - 1).unwrap();
    assert!(matches!(&did, Did::Scheduled(ns, why) if ns == &[1] && why.contains("work")), "{did:?}");
    assert_eq!(h.inner.ff_calls, 0);
    assert_eq!(h.saved[0], [old.clone(), Closing { since: end - 1, ..closing(1, true) }]);
    assert_eq!(s.closing, [old.clone()]);
    let mut restarted = h.kept.take().unwrap();
    assert_eq!(restarted.closing, [old]);
    assert!(restarted.cur.is_some() && restarted.refusal.is_none());
    h.inner.later = None;
    assert_eq!(step(&mut restarted, &mut h, &LIM, end + 1).unwrap(), Did::Merged(vec![1]));
    assert_eq!(h.inner.ff_calls, 1);
    assert_eq!(h.finishes, [1]);
}

#[test]
fn squash_observes_a_pause_during_the_get_and_a_freeze_during_the_checkpoint() {
    let pause = rules::PauseRec { repo: None, base: None, reason: "audit".into(), since: 2 };
    let set = toml::from_str("[[freeze]]\nreason = 'audit'").unwrap();
    let freeze = rules::rules_for(&set, &rules::Book::default(), "o/r", "main").unwrap();
    for (get, save, want) in [
        (Some((Rules { pause: Some(pause), ..Rules::default() }, 2)), None, Did::Paused("audit".into())),
        (None, Some((freeze, 2)), Did::Frozen("frozen: audit (until someone removes the freeze)".into())),
    ] {
        let (mut h, mut s) = (hub(&[1]), State::default());
        assert_eq!(step(&mut s, &mut h, &LIM, 0).unwrap(), Did::Started(vec![1]));
        h.after_get = get;
        h.after_save = save;
        assert_eq!(step(&mut s, &mut h, &LIM, 1).unwrap(), want);
        assert_eq!(h.inner.ff_calls, 0);
        assert!(h.kept.unwrap().closing.is_empty() && s.closing.is_empty());
    }
}

#[test]
fn a_squash_landing_is_written_down_before_the_base_moves_and_finished_after() {
    let mut h = hub(&[1, 2]);
    let mut s = State::default();
    assert_eq!(step(&mut s, &mut h, &LIM, 0).unwrap(), Did::Started(vec![1, 2]));
    assert_eq!(step(&mut s, &mut h, &LIM, 1).unwrap(), Did::Merged(vec![1, 2]));
    let at_move = h.kept_at_move.clone().expect("written before the base moved");
    assert_eq!(at_move.closing, [Closing { since: 1, ..closing(1, true) }, Closing { since: 1, ..closing(2, true) }]);
    assert!(at_move.cur.is_some(), "the batch is in the state written");
    assert_eq!((h.closed.len(), s.closing.len()), (2, 0));
    assert_eq!(step(&mut s, &mut h, &LIM, 2).unwrap(), Did::Idle);
}

/// Finding 12 of the seventh review: the squash commits are fetched and the debt is written down after the freeze was
/// last looked at, and the base moves right after: a freeze that begins meanwhile holds the move, and what was written
/// down for a landing that did not happen is taken back.
#[test]
fn a_freeze_that_begins_while_the_squash_commits_are_fetched_holds_the_move_and_takes_back_what_was_written() {
    use super::freeze::{at, rules, DURING, RELEASE};
    let mut h = hub(&[1]);
    let mut s = State::default();
    assert_eq!(step(&mut s, &mut h, &LIM, 0).unwrap(), Did::Started(vec![1]));
    h.after_get = Some((rules(RELEASE), at(DURING)));
    let did = step(&mut s, &mut h, &LIM, 1).unwrap();
    assert!(matches!(did, Did::Held(..) | Did::Frozen(..)), "{did:?}");
    assert!(h.inner.base.is_empty(), "the base moved under a freeze: {:?}", h.inner.base);
    assert!(s.closing.is_empty(), "what was written down for a landing that did not happen stays: {:?}", s.closing);
}

#[test]
fn what_a_dead_pass_left_landing_is_finished_when_the_base_holds_it_and_dropped_when_not() {
    let mut h = hub(&[1, 2]);
    // The base was moved to #1's landing before the process died; #2's never happened.
    h.inner.base = vec![1];
    let mut s = State { closing: vec![closing(1, true), closing(2, true)], ..State::default() };
    assert_eq!(step(&mut s, &mut h, &LIM, 5).unwrap(), Did::Started(vec![2]));
    assert_eq!((h.finishes.as_slice(), h.closed.contains(&1), s.closing.as_slice()), (&[1][..], true, &[][..]));
}

#[test]
fn a_pull_request_whose_close_keeps_failing_stays_owed_out_of_every_batch_and_is_asked_less_often() {
    let mut h = hub(&[1]);
    h.refused.insert(1);
    let mut s = State::default();
    assert_eq!(step(&mut s, &mut h, &LIM, 0).unwrap(), Did::Started(vec![1]));
    assert_eq!(step(&mut s, &mut h, &LIM, 1).unwrap(), Did::Merged(vec![1]));
    // Two hundred more land meanwhile.
    h.inner.ready.extend(2..202);
    let (mut t, mut passes) = (2, 0);
    while (2..202).any(|n| !h.closed.contains(&n)) {
        step(&mut s, &mut h, &LIM, t).unwrap();
        (t, passes) = (t + 30, passes + 1);
        assert!(passes < 200, "the others do not land");
    }
    assert!(h.builds.iter().skip(1).all(|b| !b.contains(&1)), "{:?}", h.builds);
    assert_eq!(s.closing.iter().map(|o| (o.number, o.landing)).collect::<Vec<_>>(), [(1, false)]);
    let tries = h.finishes.iter().filter(|n| **n == 1).count();
    assert!(tries as u32 == s.closing[0].tries && tries < 12, "{tries} tries in {passes} passes");
    assert!(s.closing[0].why.contains("403") && s.closing[0].next > t, "{:?}", s.closing[0]);
    h.refused.clear();
    assert_eq!(step(&mut s, &mut h, &LIM, t + 3600).unwrap(), Did::Idle);
    assert!(h.closed.contains(&1) && s.closing.is_empty());
}

#[test]
fn a_state_that_cannot_be_written_moves_no_base() {
    let mut h = hub(&[1]);
    let mut s = State::default();
    assert_eq!(step(&mut s, &mut h, &LIM, 0).unwrap(), Did::Started(vec![1]));
    h.keep_fails = true;
    let err = step(&mut s, &mut h, &LIM, 1).unwrap_err();
    assert!(err.contains("disk full") && err.contains("not moved"), "{err}");
    assert_eq!((h.inner.ff_calls, s.closing.len(), s.cur.is_some()), (0, 0, true));
    h.keep_fails = false;
    assert_eq!(step(&mut s, &mut h, &LIM, 2).unwrap(), Did::Merged(vec![1]));
}

#[test]
fn with_as_many_owed_as_may_be_nothing_more_lands() {
    let mut h = hub(&[1]);
    let full: Vec<Closing> = (1000..1000 + crate::core::owe::OWED_MAX as u64).map(|n| Closing { next: u64::MAX, ..closing(n, false) }).collect();
    let mut s = State { closing: full, ..State::default() };
    assert_eq!(step(&mut s, &mut h, &LIM, 0).unwrap(), Did::Started(vec![1]));
    match step(&mut s, &mut h, &LIM, 1).unwrap() {
        Did::Held(v) => assert!(v.len() == 1 && v[0].0 == 1 && v[0].1.contains("could not finish"), "{v:?}"),
        d => panic!("{d:?}"),
    }
    assert_eq!((h.inner.ff_calls, s.closing.len(), s.cur.is_some()), (0, crate::core::owe::OWED_MAX, true));
}

#[test]
fn one_pull_request_lands_when_the_owed_would_then_be_exactly_as_many_as_may_be() {
    let mut h = hub(&[1]);
    let owed: Vec<Closing> = (1000..1000 + crate::core::owe::OWED_MAX as u64 - 1).map(|n| Closing { next: u64::MAX, ..closing(n, false) }).collect();
    let mut s = State { closing: owed, ..State::default() };
    assert_eq!(step(&mut s, &mut h, &LIM, 0).unwrap(), Did::Started(vec![1]));
    assert_eq!(step(&mut s, &mut h, &LIM, 1).unwrap(), Did::Merged(vec![1]));
}

#[test]
fn a_dry_run_finishes_nothing_and_still_keeps_an_owed_pull_request_out() {
    let mut h = hub(&[1, 2]);
    h.dry = true;
    let mut s = State { closing: vec![closing(1, false)], ..State::default() };
    assert_eq!(step(&mut s, &mut h, &LIM, 0).unwrap(), Did::Started(vec![2]));
    assert!(h.finishes.is_empty() && s.closing.len() == 1);
}

#[test]
fn a_pull_request_labelled_again_at_the_head_that_landed_is_taken_out_once_and_not_built() {
    let mut h = hub(&[1]);
    let mut s = State::default();
    assert_eq!(step(&mut s, &mut h, &LIM, 0).unwrap(), Did::Started(vec![1]));
    assert_eq!(step(&mut s, &mut h, &LIM, 1).unwrap(), Did::Merged(vec![1]));
    assert_eq!(s.landed, [(1, "h1".to_string(), "s1".to_string())]);
    // A person reopens it at the same head, with the label still on.
    h.closed.remove(&1);
    assert_eq!(step(&mut s, &mut h, &LIM, 2).unwrap(), Did::Idle);
    assert_eq!(step(&mut s, &mut h, &LIM, 3).unwrap(), Did::Idle);
    assert_eq!(h.inner.ejected, [(1, "this commit already landed as s1; push a new commit to queue it again".to_string())]);
    assert_eq!(h.builds, [vec![1]], "built once");
}

#[test]
fn what_landed_is_kept_for_the_newest_few_thousand_only() {
    let max = crate::core::owe::LANDED_MAX as u64;
    let mut h = hub(&[]);
    let landed = (1..=max).map(|n| (n, format!("h{n}"), format!("s{n}"))).collect();
    let mut s = State { landed, closing: vec![closing(max + 1, false)], ..State::default() };
    step(&mut s, &mut h, &LIM, 0).unwrap();
    assert_eq!((s.landed.len() as u64, s.landed.front().map(|l| l.0), s.landed.back().map(|l| l.0)), (max, Some(2), Some(max + 1)));
}

#[test]
fn a_batch_kept_without_its_heads_writes_its_landing_with_the_heads_read_first() {
    let mut h = hub(&[1, 2]);
    let mut s = State::default();
    assert_eq!(step(&mut s, &mut h, &LIM, 0).unwrap(), Did::Started(vec![1, 2]));
    // As a state written before heads were kept has it.
    s.cur.as_mut().unwrap().heads.clear();
    assert_eq!(step(&mut s, &mut h, &LIM, 1).unwrap(), Did::Merged(vec![1, 2]));
    let at_move = h.kept_at_move.clone().expect("written before the base moved");
    assert_eq!(at_move.closing.iter().map(|o| o.head.as_str()).collect::<Vec<_>>(), ["h1", "h2"]);
    // One that left the queue meanwhile does not block the landing for ever: GitHub is asked about
    // the members, the batch is called off, nothing is written, the base stays, and the rest is
    // queued again.
    let mut h = hub(&[1, 2]);
    let mut s = State::default();
    assert_eq!(step(&mut s, &mut h, &LIM, 0).unwrap(), Did::Started(vec![1, 2]));
    s.cur.as_mut().unwrap().heads.clear();
    h.inner.ready.retain(|n| *n != 1);
    assert_eq!(step(&mut s, &mut h, &LIM, 1).unwrap(), Did::CalledOff(vec![2], vec![1]));
    assert_eq!((h.inner.ff_calls, s.closing.len(), s.cur.is_none()), (0, 0, true));
    assert_eq!(s.pending.front().map(|p| p.prs.clone()), Some(vec![2]));
    // The next pass builds the rest and lands it with the heads it read.
    assert_eq!(step(&mut s, &mut h, &LIM, 2).unwrap(), Did::Started(vec![2]));
    assert_eq!(step(&mut s, &mut h, &LIM, 3).unwrap(), Did::Merged(vec![2]));
    // When none is left, the batch is called off with nothing to queue again.
    let mut h = hub(&[1]);
    let mut s = State::default();
    assert_eq!(step(&mut s, &mut h, &LIM, 0).unwrap(), Did::Started(vec![1]));
    s.cur.as_mut().unwrap().heads.clear();
    h.inner.ready.clear();
    assert_eq!(step(&mut s, &mut h, &LIM, 1).unwrap(), Did::CalledOff(vec![], vec![1]));
    assert_eq!((h.inner.ff_calls, s.closing.len(), s.cur.is_none()), (0, 0, true));
}

#[test]
fn doctor_names_an_entry_owed_for_an_hour() {
    let o = Closing { commit: "0123456789abcdef".into(), tries: 4, why: "close #7: 403".into(), since: 100, ..closing(7, false) };
    let s = State { closing: vec![o], ..State::default() };
    assert!(crate::core::owe::late(&s, 100 + crate::core::owe::LATE_SECS - 1).is_empty());
    assert_eq!(crate::core::owe::late(&s, 100 + crate::core::owe::LATE_SECS), ["#7 landed as 0123456789ab 60 min ago and is not finished after 4 tries (last: close #7: 403)"]);
}
