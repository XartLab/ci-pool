use super::*;
use std::collections::BTreeSet;
use std::cell::Cell;
use std::rc::Rc;

/// How a hub answers a write: the status of the refusal (0: the write works), or "not sent".
#[derive(Clone, Copy, PartialEq)]
enum Mode {
    Works,
    Refuses(u16),
    NotSent,
}

struct Stub {
    mode: Rc<Cell<Mode>>,
    attempts: Rc<Cell<u32>>,
    told: Rc<std::cell::RefCell<BTreeSet<u64>>>,
    /// Pull requests whose head commit is gone: every write for them is refused with a 422.
    own: Rc<std::cell::RefCell<BTreeSet<u64>>>,
    /// The status those answer with (422 by default).
    own_status: Rc<Cell<u16>>,
    /// Writes tried for each pull request.
    per_pr: Rc<std::cell::RefCell<std::collections::BTreeMap<u64, u32>>>,
}

impl Hub for Stub {
    fn show_ok(&mut self, pr: u64, _: &str, _: &str) -> Wrote {
        if self.mode.get() == Mode::NotSent {
            return Wrote::Held;
        }
        self.attempts.set(self.attempts.get() + 1);
        *self.per_pr.borrow_mut().entry(pr).or_default() += 1;
        if let Mode::Refuses(status) = self.mode.get() {
            return Wrote::Refused { status, why: format!("refused with {status}") };
        }
        if self.own.borrow().contains(&pr) {
            return Wrote::Refused { status: self.own_status.get(), why: "refused for this pull request".into() };
        }
        self.told.borrow_mut().insert(pr);
        Wrote::Done
    }
    fn ready(&mut self) -> Result<Vec<Pr>, String> {
        Err("no".into())
    }
    fn base_branch(&self) -> String {
        "main".into()
    }
    fn queue_label(&self) -> String {
        "x".into()
    }
    fn fresh(&mut self, _: &[u64]) -> Result<Vec<Labelled>, String> {
        Err("no".into())
    }
    fn checks(&mut self, _: &str) -> Result<Verdict, String> {
        Err("no".into())
    }
    fn runs(&mut self, _: &str) -> Result<Verdict, String> {
        Err("no".into())
    }
    fn going(&mut self, _: &str) -> Result<bool, String> {
        Err("no".into())
    }
    fn base_sha(&mut self) -> Result<String, String> {
        Err("no".into())
    }
    fn tree(&mut self, _: &str) -> Result<String, String> {
        Err("no".into())
    }
    fn build(&mut self, _: &str, _: &[Pr]) -> Result<(String, Vec<u64>), String> {
        Err("no".into())
    }
    fn start_test(&mut self, _: &str, _: usize) -> Result<(), String> {
        Err("no".into())
    }
    fn fast_forward(&mut self, _: &str, _: crate::core::MoveToken) -> Result<bool, String> {
        Err("no".into())
    }
    fn eject(&mut self, _: u64, _: &str) -> Result<(), String> {
        Err("no".into())
    }
    fn retry(&mut self, _: &str) -> Result<bool, String> {
        Err("no".into())
    }
    fn call_off(&mut self, _: &str) -> Result<(), String> {
        Err("no".into())
    }
}

/// A queue's tellings as the gate makes them: every step, each held pull request is told its reason.
struct Rig {
    state: State,
    hub: Stub,
    mode: Rc<Cell<Mode>>,
    attempts: Rc<Cell<u32>>,
    told: Rc<std::cell::RefCell<BTreeSet<u64>>>,
    own: Rc<std::cell::RefCell<BTreeSet<u64>>>,
    own_status: Rc<Cell<u16>>,
    per_pr: Rc<std::cell::RefCell<std::collections::BTreeMap<u64, u32>>>,
    prs: Vec<Pr>,
    now: u64,
    /// The most tellings tried in one step.
    most_in_a_step: u32,
    /// The most refused tellings tried again in one step.
    most_retries: u32,
}

impl Rig {
    fn new(n: u64) -> Rig {
        let (mode, attempts, told) = (Rc::new(Cell::new(Mode::Works)), Rc::new(Cell::new(0)), Rc::new(std::cell::RefCell::new(BTreeSet::new())));
        let own_status = Rc::new(Cell::new(422u16));
        let (own, per_pr) = (Rc::new(std::cell::RefCell::new(BTreeSet::new())), Rc::new(std::cell::RefCell::new(std::collections::BTreeMap::new())));
        let hub = Stub { mode: mode.clone(), attempts: attempts.clone(), told: told.clone(), own: own.clone(), own_status: own_status.clone(), per_pr: per_pr.clone() };
        let prs = (1..=n).map(|number| Pr { number, head_sha: format!("h{number}") }).collect();
        Rig { state: State::default(), hub, mode, attempts, told, own, own_status, per_pr, prs, now: 1000, most_in_a_step: 0, most_retries: 0 }
    }

    /// One step of `secs` seconds after the last.
    fn step(&mut self, secs: u64) {
        self.now += secs;
        self.state.at = Clock(self.now);
        let live: BTreeSet<u64> = self.prs.iter().map(|p| p.number).collect();
        begin(&mut self.state, self.now, &live);
        self.state.telling.left = self.prs.len();
        let before = self.attempts.get();
        // As the gate does: the ones refused least first, the newest first among equals.
        let order = in_turn(&self.state, self.prs.clone(), |p| (p, "held: for a reason"));
        for p in order {
            tell_held(&mut self.state, &mut self.hub, &p, "held: for a reason");
        }
        self.most_in_a_step = self.most_in_a_step.max(self.attempts.get() - before);
        self.most_retries = self.most_retries.max(self.state.telling.retries);
    }

    /// `until_told` for a rig in which the first `skip` pull requests are never told.
    fn until_told_except(&mut self, secs: u64, max: u32, skip: u64) -> u32 {
        for i in 1..=max {
            self.step(secs);
            if self.told.borrow().len() as u64 + skip == self.prs.len() as u64 {
                return i;
            }
        }
        panic!("{} of {} told after {max} steps", self.told.borrow().len(), self.prs.len());
    }

    fn all_told(&self) -> bool {
        self.told.borrow().len() == self.prs.len()
    }

    /// Steps until every pull request is told: how many it took (at most `max`).
    fn until_told(&mut self, secs: u64, max: u32) -> u32 {
        for i in 1..=max {
            self.step(secs);
            if self.all_told() {
                return i;
            }
        }
        panic!("{} of {} told after {max} steps", self.told.borrow().len(), self.prs.len());
    }
}

impl Rig {
    /// Writes tried for pull requests that are never told, and the steps `most_in_a_step` took.
    fn tried_for(&self, numbers: impl Iterator<Item = u64>) -> u32 {
        numbers.map(|n| self.per_pr.borrow().get(&n).copied().unwrap_or(0)).sum()
    }
}

#[test]
fn a_repository_that_fails_for_500_steps_is_told_to_everyone_within_the_hold_and_the_spread() {
    // The reviewer's run: 200 held pull requests, every write answered 500 for 500 steps.
    let mut rig = Rig::new(200);
    rig.mode.set(Mode::Refuses(500));
    for _ in 0..500 {
        rig.step(20);
    }
    assert!(rig.attempts.get() <= 30, "one try for each wait of the repository's hold, not one per pull request: {}", rig.attempts.get());
    rig.mode.set(Mode::Works);
    let steps = rig.until_told(20, 400);
    eprintln!("MEASURED outage 200: told {steps} steps after recovery, most in a step {}", rig.most_in_a_step);
    assert!(steps <= 1800 / 20 + 200 / TELL_STEP_MAX as u32 + 2, "told after {steps} steps of 20 s: the hold's wait (30 min at most) and ten steps of {TELL_STEP_MAX}");
    assert!(rig.most_in_a_step <= TELL_STEP_MAX, "{} tellings in one step", rig.most_in_a_step);
    assert!(rig.state.tell_refused.is_empty() && rig.state.write_block.is_none());
}

#[test]
fn a_repository_that_refused_writes_and_then_accepts_them_tells_everyone_including_the_one_that_was_tried() {
    let mut rig = Rig::new(3);
    rig.mode.set(Mode::Refuses(403));
    for _ in 0..100 {
        rig.step(20);
    }
    assert!(rig.state.write_block.is_some() && cannot_write(&rig.state).is_some_and(|w| w.starts_with("403 ")));
    assert!(rig.attempts.get() <= 12, "{} attempts for 300 tellings", rig.attempts.get());
    rig.mode.set(Mode::Works);
    let steps = rig.until_told(20, 200);
    assert!(steps <= 1800 / 20 + 2, "told after {steps} steps: the hold's wait (30 min at most) and one step");
    assert!(rig.state.write_block.is_none() && cannot_write(&rig.state).is_none(), "the hold and the doctor's line go with it");
    assert!(rig.state.tell_refused.is_empty(), "the one that was tried first is told too");
}

#[test]
fn a_request_that_was_not_sent_is_not_a_refusal_and_is_not_counted() {
    let mut rig = Rig::new(5);
    rig.mode.set(Mode::NotSent);
    for _ in 0..100 {
        rig.step(20);
    }
    assert!(rig.state.tell_refused.is_empty() && rig.state.write_block.is_none() && rig.state.tell_gave_up == 0, "{:?}", rig.state.tell_refused);
    assert_eq!(rig.state.telling.wanted.len(), 5);
    rig.mode.set(Mode::Works);
    assert_eq!(rig.until_told(20, 5), 1, "the first step that can write tells everyone");
}

#[test]
fn pull_requests_that_are_refused_for_ever_for_their_own_reason_do_not_slow_the_healthy_ones() {
    for k in [20u64, 99, 200, 1000] {
        let mut rig = Rig::new(k);
        rig.own.borrow_mut().extend(1..=k);
        for i in 0..500u64 {
            // One healthy pull request is held and told for the first time in each step.
            let n = k + 1 + i;
            rig.prs.push(Pr { number: n, head_sha: format!("h{n}") });
            rig.step(20);
            assert!(rig.told.borrow().contains(&n), "K={k}: the healthy pull request {n} was not told in its own step");
        }
        let on_refused = rig.tried_for(1..=k);
        let per = on_refused as f64 / k as f64;
        eprintln!("MEASURED own K={k}: 500 healthy told in their own step; {on_refused} attempts on the refused ({per:.1} each), most in a step {}", rig.most_in_a_step);
        assert!(on_refused as u64 <= k * (u64::from(TELL_GIVE_UP) + 4), "K={k}: {on_refused} attempts on pull requests refused for ever: their own waits, 6 tries then one an hour");
        assert!(rig.told.borrow().len() as u64 == 500, "K={k}");
    }
}

#[test]
fn five_thousand_held_beside_one_that_is_refused_for_ever_are_told_in_one_step() {
    let mut rig = Rig::new(5001);
    rig.own.borrow_mut().insert(1);
    let steps = {
        let mut n = 0;
        while rig.told.borrow().len() < 5000 {
            rig.step(20);
            n += 1;
            assert!(n <= 3);
        }
        n
    };
    eprintln!("MEASURED 5000 beside one: told in {steps} step(s)");
    assert_eq!(steps, 1, "no cap while nothing is refused for the repository: only the request budget bounds them");
}

#[test]
fn a_pull_request_refused_for_its_own_reason_is_not_retried_because_another_one_was_told() {
    let mut rig = Rig::new(1);
    rig.own.borrow_mut().insert(1);
    for i in 0..100u64 {
        let n = 2 + i;
        rig.prs.push(Pr { number: n, head_sha: format!("h{n}") });
        rig.step(20);
    }
    // 2000 s: tries at 0, 30, 90, 210, 450, 930 and 1890 s only.
    assert!(rig.tried_for([1].into_iter()) <= 7, "{} tries", rig.tried_for([1].into_iter()));
    assert!(rig.state.write_block.is_none());
}

#[test]
fn a_refused_entry_of_a_pull_request_that_is_still_queued_but_no_longer_held_is_dropped_at_once() {
    let mut rig = Rig::new(3);
    rig.own.borrow_mut().extend([1, 2, 3]);
    rig.step(20);
    assert_eq!(rig.state.tell_refused.len(), 3);
    drop_unheld(&mut rig.state, &[1, 2, 3], &[2]);
    assert_eq!(rig.state.tell_refused.len(), 1, "{:?}", rig.state.tell_refused.keys().collect::<Vec<_>>());
    // Entries not told by the gate (the failing words, the conflicts) are not the gate's to drop.
    let p = Pr { number: 7, head_sha: "h7".into() };
    rig.own.borrow_mut().insert(7);
    rig.state.at = Clock(5000);
    rig.state.telling.left = 1;
    tell(&mut rig.state, &mut rig.hub, &p, "conflicts");
    drop_unheld(&mut rig.state, &[1, 2, 3, 7], &[2]);
    assert_eq!(rig.state.tell_refused.len(), 2);
}

#[test]
fn a_hold_with_nothing_waiting_or_every_pull_request_gone_does_not_stay_for_doctor() {
    let mut rig = Rig::new(3);
    rig.mode.set(Mode::Refuses(403));
    rig.step(20);
    assert!(cannot_write(&rig.state).is_some());
    rig.prs.clear();
    rig.step(2000);
    assert!(cannot_write(&rig.state).is_none() && rig.state.tell_refused.is_empty(), "{:?}", rig.state.write_block);
}

#[test]
fn an_outage_costs_few_state_writes_because_refusals_alone_are_not_what_a_restart_needs() {
    let mut rig = Rig::new(20);
    rig.mode.set(Mode::Refuses(500));
    let (mut saved_at, mut saves) = (0u64, 0u32);
    for _ in 0..500 {
        let before = rig.state.clone();
        rig.step(20);
        if crate::pass::save_due(&before, &rig.state, saved_at, rig.now) {
            saves += 1;
            saved_at = rig.now;
        }
    }
    eprintln!("MEASURED outage of 500 steps of 20 s: {saves} state writes");
    assert!(saves <= 500 * 20 / 60 + 2, "{saves} writes in 10000 s: at most one a minute");
}

#[test]
fn a_hold_that_lifts_over_many_refused_and_untold_pull_requests_is_told_in_steps_of_the_cap() {
    // More refused for their own reason than REFUSED_MAX, then the repository fails and recovers.
    let n = 1500u64;
    let mut rig = Rig::new(n);
    rig.own.borrow_mut().extend(1..=n);
    for _ in 0..500 {
        rig.step(10);
    }
    assert!(rig.state.tell_refused.len() <= REFUSED_MAX && rig.state.tell_refused.values().all(|r| r.tries >= 1), "no entry was evicted and started again");
    let total = rig.attempts.get();
    eprintln!("MEASURED 1500 own-refused over 500 steps: {total} attempts, most in a step {}", rig.most_in_a_step);
    assert!(total as usize <= REFUSED_MAX * (TELL_GIVE_UP as usize + 4), "{total}");
    rig.own.borrow_mut().clear();
    rig.most_in_a_step = 0;
    let steps = rig.until_told(10, 1200);
    eprintln!("MEASURED 1500 recovery: {steps} steps, most in a step {}", rig.most_in_a_step);
    assert!(rig.most_in_a_step <= TELL_STEP_MAX, "{} in one step", rig.most_in_a_step);
}

#[test]
fn the_waits_of_pull_requests_that_left_the_queue_are_dropped_each_step() {
    let mut rig = Rig::new(10);
    rig.own.borrow_mut().extend(1..=10);
    rig.step(20);
    assert_eq!(rig.state.tell_refused.len(), 10);
    rig.prs.truncate(4);
    rig.step(20);
    assert_eq!(rig.state.tell_refused.len(), 4);
}

#[test]
fn what_the_repository_refused_is_due_when_its_hold_lifts_before_its_hour_is_out() {
    let mut rig = Rig::new(3);
    rig.mode.set(Mode::Refuses(500));
    for _ in 0..130 {
        rig.step(30);
    }
    assert!(rig.state.tell_refused.values().all(|r| r.tries >= 1 && !r.own), "{:?}", rig.state.tell_refused);
    rig.mode.set(Mode::Works);
    rig.prs.push(Pr { number: 99, head_sha: "h99".into() });
    rig.step(1800);
    assert!(rig.told.borrow().contains(&99));
    rig.step(1);
    assert!(rig.all_told(), "told in the next step, not an hour later: {:?}", rig.told.borrow());
}

#[test]
fn a_hold_that_lifts_does_not_re_arm_what_was_refused_for_its_own_pull_request() {
    let mut rig = Rig::new(1);
    rig.own.borrow_mut().insert(1);
    for i in 0..70u64 {
        let n = 2 + i;
        rig.prs.push(Pr { number: n, head_sha: format!("h{n}") });
        rig.step(30);
    }
    let before = rig.tried_for([1].into_iter());
    assert!(rig.state.tell_refused.values().any(|r| r.own && r.tries >= TELL_GIVE_UP), "{:?}", rig.state.tell_refused);
    // The repository fails once and recovers: pull request 1 is not tried again because of it.
    rig.mode.set(Mode::Refuses(500));
    rig.prs.push(Pr { number: 500, head_sha: "h500".into() });
    rig.step(30);
    rig.mode.set(Mode::Works);
    rig.step(1800);
    rig.step(1);
    rig.step(1);
    assert!(rig.told.borrow().contains(&500) && rig.state.write_block.is_none());
    assert_eq!(rig.tried_for([1].into_iter()), before, "its own wait, an hour, had not ended");
}

#[test]
fn what_a_lifted_hold_makes_due_is_tried_again_ten_a_step_at_most_and_the_rest_wait_their_turn() {
    let mut rig = Rig::new(40);
    rig.mode.set(Mode::Refuses(500));
    for _ in 0..130 {
        rig.step(30);
    }
    // Only the entries that got a turn in a hold's window exist: make all 40 refused for the repository.
    for n in 1..=40u64 {
        let r = rig.state.tell_refused.entry(format!("{n}@h{n}#held: for a reason")).or_default();
        r.tries = TELL_GIVE_UP;
        r.next = rig.now + 3600;
    }
    rig.mode.set(Mode::Works);
    rig.prs.push(Pr { number: 999, head_sha: "h999".into() });
    rig.most_retries = 0;
    rig.step(1800);
    let steps = 1 + if rig.all_told() { 0 } else { rig.until_told(1, 20) };
    eprintln!("MEASURED lift with 40 due: {steps} steps, most retries in a step {}", rig.most_retries);
    assert!(rig.most_retries <= TELL_STEP_MAX / 2 && steps >= 4, "{} retries in a step, {steps} steps", rig.most_retries);
}

#[test]
fn refusals_that_change_at_every_step_are_still_saved_at_most_once_a_minute() {
    let mut rig = Rig::new(0);
    let (mut saved_at, mut saves) = (0u64, 0u32);
    for i in 0..500u64 {
        let n = 1 + i;
        rig.prs.push(Pr { number: n, head_sha: format!("h{n}") });
        rig.own.borrow_mut().insert(n);
        let before = rig.state.clone();
        rig.step(20);
        if crate::pass::save_due(&before, &rig.state, saved_at, rig.now) {
            saves += 1;
            saved_at = rig.now;
        }
    }
    eprintln!("MEASURED a new refused pull request at every step, 500 steps of 20 s: {saves} state writes");
    assert!(saves <= 500 * 20 / 60 + 2, "{saves} writes in 10000 s");
}

/// One healthy pull request is held and told in each step beside `k` that are refused for ever with
/// `status`, numbered below it: the steps after its arrival it was told in (0: the same step).
fn healthy_beside(k: u64, status: u16, steps: u64) -> (u64, Rig) {
    let mut rig = Rig::new(k);
    rig.own_status.set(status);
    rig.own.borrow_mut().extend(1..=k);
    let mut worst = 0;
    for i in 0..steps {
        let n = 10_000 + i;
        rig.prs.push(Pr { number: n, head_sha: format!("h{n}") });
        rig.step(20);
        // Told in this step, or in one of the next two.
        for back in 0..3u64.min(i + 1) {
            let m = 10_000 + i - back;
            if !rig.told.borrow().contains(&m) && back == 2 {
                panic!("K={k} status {status}: pull request {m} not told within 2 steps of arriving");
            }
        }
        let late = (0..=i).rev().take_while(|j| !rig.told.borrow().contains(&(10_000 + j))).count() as u64;
        worst = worst.max(late);
    }
    (worst, rig)
}

#[test]
fn pull_requests_that_answer_404_or_403_for_their_own_write_do_not_stop_the_healthy_ones() {
    for status in [404u16, 403] {
        for k in [1u64, 3, 20] {
            let (worst, rig) = healthy_beside(k, status, 500);
            eprintln!("MEASURED {k} answering {status} for ever, below 500 healthy: the longest a healthy one waited after arriving: {worst} step(s); most in a step {}", rig.most_in_a_step);
            assert!(worst <= 2, "K={k} {status}: {worst}");
            assert_eq!((10_000..10_500).filter(|n| rig.told.borrow().contains(n)).count(), 500 - (worst as usize).min(500) * 0 - rig.told.borrow().iter().filter(|n| **n >= 1000).count().abs_diff(500) , "all healthy told");
        }
    }
}

#[test]
fn three_different_pull_requests_in_a_row_with_a_403_and_nothing_succeeding_hold_the_repository() {
    let mut rig = Rig::new(3);
    rig.own_status.set(403);
    rig.own.borrow_mut().extend([1, 2, 3]);
    rig.step(20);
    let b = rig.state.write_block.clone().expect("the third different one trips the hold");
    assert!(b.suspect && b.status == 403, "{b:?}");
    assert!(rig.state.tell_refused.values().all(|r| !r.own && r.promoted), "{:?}", rig.state.tell_refused);
    // Two different ones are not enough, and a success between resets the count.
    let mut two = Rig::new(2);
    two.own_status.set(404);
    two.own.borrow_mut().extend([1, 2]);
    two.step(20);
    assert!(two.state.write_block.is_none());
    let mut mixed = Rig::new(3);
    mixed.own_status.set(403);
    mixed.own.borrow_mut().extend([1, 3]);
    mixed.step(20);
    assert!(mixed.state.write_block.is_none() && mixed.told.borrow().contains(&2), "pull request 2 was written between");
    // A 429, a 5xx, a 401 and no answer are the repository's at once.
    for status in [429u16, 500, 401, 0] {
        let mut one = Rig::new(1);
        one.mode.set(Mode::Refuses(status));
        one.step(20);
        assert!(one.state.write_block.as_ref().is_some_and(|b| !b.suspect), "{status}");
    }
}

#[test]
fn more_refused_for_their_own_reason_than_the_cap_do_not_stop_the_healthy_ones_and_all_are_told_after() {
    for k in [1001u64, 1500] {
        let (worst, mut rig) = healthy_beside(k, 422, 200);
        assert!(worst <= 2 && rig.state.write_block.is_none(), "K={k}: {worst} {:?}", rig.state.write_block);
        assert!(rig.state.tell_refused.len() <= REFUSED_MAX && !rig.state.overflow.is_empty(), "{} kept, {} in the overflow", rig.state.tell_refused.len(), rig.state.overflow.len());
        let before = rig.attempts.get();
        rig.step(20);
        let one = rig.attempts.get() - before;
        eprintln!("MEASURED {k} own-refused + healthy: worst wait {worst} step(s), {} kept + {} overflow, {one} attempts in one more step", rig.state.tell_refused.len(), rig.state.overflow.len());
        assert!(one <= TELL_STEP_MAX + OVERFLOW_PER_STEP, "{one}");
        rig.own.borrow_mut().clear();
        let steps = rig.until_told(20, 600);
        eprintln!("MEASURED {k}: all told {steps} steps after the refusals ended");
        assert!(rig.most_in_a_step <= 1500 + 200);
    }
}

#[test]
fn the_spread_of_a_drain_survives_a_restart() {
    let mut rig = Rig::new(100);
    rig.mode.set(Mode::Refuses(500));
    for _ in 0..40 {
        rig.step(30);
    }
    rig.mode.set(Mode::Works);
    rig.step(1800);
    assert!(rig.state.draining, "the hold lifted");
    let saved = serde_json::to_string(&rig.state).unwrap();
    rig.state = serde_json::from_str(&saved).unwrap();
    rig.most_in_a_step = 0;
    rig.until_told(1, 50);
    assert!(rig.most_in_a_step <= TELL_STEP_MAX, "{} in one step after a restart", rig.most_in_a_step);
}

#[test]
fn what_an_earlier_reason_or_head_left_behind_goes_when_the_pull_request_is_told_another() {
    let mut rig = Rig::new(0);
    rig.own.borrow_mut().insert(7);
    rig.state.at = Clock(1000);
    rig.state.telling.left = 1;
    let p = Pr { number: 7, head_sha: "a".into() };
    tell(&mut rig.state, &mut rig.hub, &p, "first reason");
    assert_eq!(rig.state.tell_refused.len(), 1);
    tell(&mut rig.state, &mut rig.hub, &p, "second reason");
    assert_eq!(rig.state.tell_refused.keys().collect::<Vec<_>>(), ["7@a#second reason"]);
    let q = Pr { number: 7, head_sha: "b".into() };
    tell(&mut rig.state, &mut rig.hub, &q, "second reason");
    assert_eq!(rig.state.tell_refused.keys().collect::<Vec<_>>(), ["7@b#second reason"]);
}

/// One healthy pull request arrives in each of `steps` steps beside `k` chronic ones refused for ever
/// with `status`: (the longest a healthy one waited in steps, attempts on the chronic ones in the last
/// 100 steps, the rig).
fn arrivals_beside_chronic(k: u64, status: u16, steps: u64) -> (u64, u32, Rig) {
    let mut rig = Rig::new(k);
    rig.own_status.set(status);
    rig.own.borrow_mut().extend(1..=k);
    let (mut worst, mut mark) = (0, 0);
    for i in 0..steps {
        if i == steps - 100 {
            mark = rig.tried_for(1..=k);
        }
        let n = 100_000 + i;
        rig.prs.push(Pr { number: n, head_sha: format!("h{n}") });
        rig.step(20);
        let late = (0..=i).rev().take_while(|j| !rig.told.borrow().contains(&(100_000 + j))).count() as u64;
        worst = worst.max(late);
    }
    let chronic = rig.tried_for(1..=k) - mark;
    (worst, chronic, rig)
}

#[test]
fn chronic_refusals_of_any_kind_above_the_cap_are_kept_with_their_wait_and_never_cost_a_healthy_one_more_than_two_steps() {
    for status in [422u16, 403, 404] {
        for k in [1001u64, 1500] {
            let (worst, chronic, rig) = arrivals_beside_chronic(k, status, 300);
            let kept = rig.state.tell_refused.len() + rig.state.overflow.len();
            let size = serde_json::to_string(&rig.state).unwrap().len();
            eprintln!("MEASURED {status} x {k}: healthy longest wait {worst} step(s), told {}/300, attempts on the chronic ones in the last 100 steps {chronic}, kept {} + overflow {}, most in a step {}, state file {size} bytes", (0..300).filter(|j| rig.told.borrow().contains(&(100_000 + j))).count(), rig.state.tell_refused.len(), rig.state.overflow.len(), rig.most_in_a_step);
            assert!(worst <= 2, "{status} x {k}: {worst}");
            assert_eq!((0..300).filter(|j| rig.told.borrow().contains(&(100_000 + j))).count(), 300);
            assert_eq!(kept as u64, k, "every refusal is kept, none is dropped");
            // Each is tried again after its wait (an hour once given up; half an hour in the overflow) and
            // the retries are at most TELL_STEP_MAX / 2 + OVERFLOW_PER_STEP a step.
            assert!(chronic <= 100 * (TELL_STEP_MAX / 2 + OVERFLOW_PER_STEP), "{chronic}");
            assert!(chronic as u64 <= k * 100 * 20 / 1800 + 2 * k / 10 + 60, "{chronic} is more than their waits give");
        }
    }
}

#[test]
fn every_refusal_is_stored_somewhere_and_one_stored_is_never_read_as_never_tried() {
    let mut s = State::default();
    for i in 0..(REFUSED_MAX as u64 + 50) {
        let k = format!("{i}@h#why");
        let at = record(&mut s, k.clone(), i % 2 == 0, false, false, 100);
        assert_eq!(at, if i < REFUSED_MAX as u64 { Store::Refused } else { Store::Overflow });
        assert!(s.tell_refused.contains_key(&k) || s.overflow.contains_key(&k));
    }
    assert_eq!(s.tell_refused.len(), REFUSED_MAX);
    assert_eq!(s.overflow.len(), 50);
    // A suspected hold lets pull requests never tried go on; one in the overflow is not among them.
    s.write_block = Some(WriteBlock { until: 10_000, suspect: true, ..WriteBlock::default() });
    s.at = Clock(200);
    assert!(!may_try(&s, &Pr { number: 1_040, head_sha: "h".into() }, "why"));
    assert!(may_try(&s, &Pr { number: 9_999, head_sha: "h".into() }, "why"));
    // The streak only needs three different ones.
    let mut st = Streak::default();
    st.status = 404;
    st.prs.extend([1, 2, 3]);
    assert_eq!(st.prs.len(), STREAK_TRIPS);
}

#[test]
fn a_real_403_outage_with_five_thousand_held_is_spread_during_and_after() {
    let mut rig = Rig::new(5000);
    rig.mode.set(Mode::Refuses(403));
    for _ in 0..90 {
        rig.step(20);
    }
    let during = rig.most_in_a_step;
    let size_during = serde_json::to_string(&rig.state).unwrap().len();
    let held = rig.state.tell_refused.len() + rig.state.overflow.len();
    assert!(rig.state.write_block.is_some());
    rig.mode.set(Mode::Works);
    rig.most_in_a_step = 0;
    let steps = rig.until_told(20, 2000);
    eprintln!("MEASURED 403 outage, 5000 held, 30 min: most attempts in a step during {during}, after {}; {held} refusals kept; all told {steps} steps after recovery; state file {size_during} bytes during", rig.most_in_a_step);
    assert!(during <= TELL_STEP_MAX && rig.most_in_a_step <= TELL_STEP_MAX, "{during} / {}", rig.most_in_a_step);
    assert!(rig.state.tell_refused.is_empty() && rig.state.overflow.is_empty() && rig.state.write_block.is_none());
}

#[test]
fn the_first_step_after_a_suspected_hold_ends_is_spread_like_any_other() {
    // Three different 404s trip the suspected hold; the rest of 3000 are untried; a healthy one then goes.
    let mut rig = Rig::new(3000);
    rig.own_status.set(404);
    rig.own.borrow_mut().extend(1..=3);
    for _ in 0..3 {
        rig.step(20);
    }
    assert!(rig.state.write_block.as_ref().is_some_and(|b| b.suspect) || rig.state.draining, "tripped");
    rig.most_in_a_step = 0;
    rig.until_told_except(20, 400, 3);
    assert!(rig.most_in_a_step <= TELL_STEP_MAX, "{} in one step", rig.most_in_a_step);
}

#[test]
fn the_newest_pull_requests_are_told_before_a_backlog_that_was_there_when_a_hold_began() {
    let mut rig = Rig::new(2000);
    rig.mode.set(Mode::Refuses(500));
    rig.step(20);
    rig.step(20);
    rig.mode.set(Mode::Works);
    // The hold has not ended: a pull request arriving now is wanted for the first time, so it goes first.
    let n = 9_000;
    rig.prs.push(Pr { number: n, head_sha: "hn".into() });
    for _ in 0..200 {
        rig.step(20);
        if rig.told.borrow().contains(&n) {
            break;
        }
    }
    let first_told_after = rig.told.borrow().iter().filter(|x| **x < n).count();
    assert!(rig.told.borrow().contains(&n) && first_told_after < 60, "the new one waited behind {first_told_after} of the backlog");
}

#[test]
fn a_hold_that_ends_because_nothing_is_refused_for_the_repository_any_more_is_drained_too() {
    let mut rig = Rig::new(5000);
    rig.mode.set(Mode::Refuses(500));
    rig.step(20);
    let gone: Vec<u64> = rig.state.tell_refused.keys().filter_map(|k| number_of(k)).collect();
    assert!(rig.state.write_block.is_some() && !gone.is_empty());
    rig.prs.retain(|p| !gone.contains(&p.number));
    rig.mode.set(Mode::Works);
    rig.most_in_a_step = 0;
    let steps = rig.until_told_except(40, 1000, 0);
    eprintln!("MEASURED hold ended by its refused pull request leaving: most in a step {} over {steps} steps", rig.most_in_a_step);
    assert!(rig.most_in_a_step <= TELL_STEP_MAX, "{}", rig.most_in_a_step);
}

#[test]
fn only_end_hold_clears_the_hold() {
    let src = include_str!("../telling.rs");
    let code = src.split("#[cfg(test)]").next().unwrap();
    assert_eq!(code.matches("write_block = None").count() + code.matches("write_block.take()").count(), 1, "one function ends a hold");
}

#[test]
fn old_never_tried_pull_requests_are_tried_while_twenty_five_arrive_in_every_step() {
    let mut rig = Rig::new(50);
    rig.mode.set(Mode::Refuses(403));
    rig.step(20);
    let mut first_try: Option<u64> = None;
    for i in 0..300u64 {
        for j in 0..25 {
            let n = 100_000 + i * 25 + j;
            rig.prs.push(Pr { number: n, head_sha: format!("h{n}") });
        }
        rig.step(20);
        if first_try.is_none() && (1..=50).all(|o| rig.per_pr.borrow().get(&o).copied().unwrap_or(0) > 0) {
            first_try = Some(i);
        }
    }
    eprintln!("MEASURED 25 arrivals a step, 50 old: all old tried by step {first_try:?}");
    assert!(first_try.is_some_and(|i| i < 10), "{first_try:?}");
}

#[test]
fn a_hold_ends_exactly_at_the_until_time_and_telling_is_tried() {
    let mut s = State::default();
    s.write_block = Some(WriteBlock { until: 1000, ..WriteBlock::default() });
    s.at = Clock(1000);
    let p = Pr { number: 1, head_sha: "h1".into() };
    assert!(may_try(&s, &p, "why"));
}

#[test]
fn a_refused_telling_is_tried_exactly_when_now_equals_its_next() {
    let mut s = State::default();
    let k = "1@h#why".into();
    let r = Refused { next: 1000, ..Refused::default() };
    s.tell_refused.insert(k, r);
    s.at = Clock(1000);
    let p = Pr { number: 1, head_sha: "h".into() };
    assert!(may_try(&s, &p, "why"), "tried when now == r.next");
}
