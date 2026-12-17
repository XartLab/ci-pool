//! The tests of one pass of one queue that are about its health, its panics and its tellings.
use crate::*;
use super::*;
use crate::keep::Keep;

thread_local! {
    /// How many times a test's thread wrote a queue's saved state (the disk of the tests).
    static SAVES: std::cell::Cell<u32> = const { std::cell::Cell::new(0) };
}

/// A keeper that writes nothing and counts the saved states it is asked to write.
struct Counting;

impl Keep for Counting {
    fn state(&self, _: &str, _: &State) -> Result<(), String> {
        SAVES.with(|c| c.set(c.get() + 1));
        Ok(())
    }
    fn open_list(&self, dir: &str, open: &[Repo]) -> Result<(), String> {
        Look.open_list(dir, open)
    }
    fn open_aside(&self, from: &str, to: &str) -> Result<(), String> {
        Look.open_aside(from, to)
    }
    fn status(&self, dir: &str, report: &serde_json::Value) {
        Look.status(dir, report)
    }
    fn memory(&self, path: &str, mem: &surface::Memory) -> Result<(), String> {
        Look.memory(path, mem)
    }
    fn events(&self, file: &str, evs: &[events::Event], t: u64) -> Result<(), String> {
        Look.events(file, evs, t)
    }
    fn last_good(&self, dir: &str, rec: &crate::keep::LastGood) -> Result<(), String> {
        Look.last_good(dir, rec)
    }
    fn conflicts(&self, path: &str, text: &str) -> Result<(), String> {
        Look.conflicts(path, text)
    }
    fn commands(&self, path: &str, text: &str) -> Result<(), String> {
        Look.commands(path, text)
    }
    fn commands_log(&self, path: &str, line: &str) {
        Look.commands_log(path, line)
    }
    fn conflicts_aside(&self, from: &str, to: &str, stale: &[String]) -> Result<(), String> {
        Look.conflicts_aside(from, to, stale)
    }
}

/// The limits the config's defaults give, for a test to change what it needs.
fn base_limits() -> Limits {
    crate::limits(&crate::parse("owners = [\"o\"]\n").unwrap())
}

fn run_tick_at_c(q: &mut Queue, lim: &Limits, t: u64) {
    run_tick_at(q, lim, &Counting, t)
}

/// repository is lost, and what the queue told it was in flight.
struct Seen(Vec<crate::core::Pr>, bool, bool, std::sync::Arc<std::sync::Mutex<Vec<Vec<u64>>>>, std::sync::Arc<std::sync::atomic::AtomicU8>, std::sync::Arc<std::sync::Mutex<Vec<(u64, String)>>>);
impl Seen {
    fn new(ready: Vec<crate::core::Pr>, gone: bool) -> Seen {
        Seen(ready, gone, false, Default::default(), Default::default(), Default::default())
    }
}
impl Hub for Seen {
    fn rules(&mut self) -> Result<core::Rules, String> {
        let pause = (self.4.load(std::sync::atomic::Ordering::SeqCst) == 6).then(|| core::rules::PauseRec { repo: None, base: None, reason: "release".into(), since: 1 });
        Ok(core::Rules { pause, ..Default::default() })
    }
    fn label_gone(&mut self) -> bool {
        self.1
    }
    fn repo_lost(&mut self) -> bool {
        self.2
    }
    fn show(&mut self, pr: u64, _: &str, text: &str) {
        self.5.lock().unwrap().push((pr, text.to_string()));
    }
    fn show_ok(&mut self, pr: u64, state: &str, text: &str) -> core::Wrote {
        // Mode 99: GitHub refuses the write (and the read fails).
        let mode = self.4.load(std::sync::atomic::Ordering::SeqCst);
        // Mode 98: the writes of pull requests 1 to 20 fail (500), the others work.
        if mode == 98 && pr <= 20 {
            ATTEMPTS.with(|c| c.set(c.get() + 1));
            return core::Wrote::Refused { status: 422, why: "No commit found for SHA".into() };
        }
        if mode == 99 {
            ATTEMPTS.with(|c| c.set(c.get() + 1));
            return core::Wrote::Refused { status: 403, why: "status on #1: 403 Resource not accessible (the token needs commit statuses: write)".into() };
        }
        self.show(pr, state, text);
        core::Wrote::Done
    }
    fn in_flight(&mut self, numbers: &[u64]) {
        self.3.lock().unwrap().push(numbers.to_vec());
    }
    fn ready(&mut self) -> Result<Vec<crate::core::Pr>, String> {
        match self.4.load(std::sync::atomic::Ordering::SeqCst) {
            1 => Err("GitHub did not answer".into()),
            2 => panic!("a bug in the read"),
            4 => Err(core::failing::unreachable("o/r").words),
            5 => Err(core::failing::label_missing("ready-to-merge", "o/r").words),
            98 | 99 => Err("GitHub did not answer".into()),
            m if m >= 10 => Err(format!("GitHub did not answer ({m})")),
            _ => Ok(self.0.clone()),
        }
    }
    fn cause(&mut self) -> Option<core::failing::Cause> {
        match self.4.load(std::sync::atomic::Ordering::SeqCst) {
            4 => Some(core::failing::unreachable("o/r").cause),
            5 => Some(core::failing::label_missing("ready-to-merge", "o/r").cause),
            _ => None,
        }
    }
    fn stopped(&self) -> Option<String> {
        (self.4.load(std::sync::atomic::Ordering::SeqCst) == 3).then(|| "the rate limit holds".to_string())
    }
    fn base_branch(&self) -> String {
        "main".into()
    }
    fn queue_label(&self) -> String {
        "ready-to-merge".into()
    }
    fn fresh(&mut self, numbers: &[u64]) -> Result<Vec<crate::core::Labelled>, String> {
        Ok(self.0.iter().filter(|p| numbers.contains(&p.number)).map(|p| core::Labelled {
            number: p.number, head: p.head_sha.clone(), base: self.base_branch(), labels: vec![self.queue_label()], ..Default::default()
        }).collect())
    }
    fn checks(&mut self, _: &str) -> Result<crate::core::Verdict, String> {
        Ok(crate::core::Verdict::Green)
    }
    fn runs(&mut self, _: &str) -> Result<crate::core::Verdict, String> {
        Ok(crate::core::Verdict::Pending)
    }
    fn going(&mut self, _: &str) -> Result<bool, String> {
        Ok(true)
    }
    fn base_sha(&mut self) -> Result<String, String> {
        Ok("b".into())
    }
    fn tree(&mut self, sha: &str) -> Result<String, String> {
        Ok(format!("tree-{sha}"))
    }
    fn build(&mut self, _: &str, prs: &[crate::core::Pr]) -> Result<(String, Vec<u64>), String> {
        Ok(("tip".into(), prs.iter().map(|p| p.number).collect()))
    }
    fn start_test(&mut self, _: &str, _: usize) -> Result<(), String> {
        Ok(())
    }
    fn fast_forward(&mut self, _: &str, _: crate::core::MoveToken) -> Result<bool, String> {
        Err("read only".into())
    }
    fn eject(&mut self, _: u64, _: &str) -> Result<(), String> {
        Err("read only".into())
    }
    fn retry(&mut self, _: &str) -> Result<bool, String> {
        Ok(false)
    }
    fn call_off(&mut self, _: &str) -> Result<(), String> {
        Ok(())
    }
}

/// What `tick` does with the pass's one read: ask the hub once, hand the list to the surface.
fn shown_by(q: &mut Queue, before: &State, did: &Result<Did, String>, t: u64, lim: &Limits) -> (Vec<String>, Vec<serde_json::Value>) {
    q.state.telling.left = lim.told.max(1);
    let ready = q.hub.ready().unwrap();
    surface_pass(q, before, did, t, lim, &ready, &Look)
}

fn dry_queue(ready: &[u64], state: State) -> Queue {
    let names = gh::Names { repo: "o/r".into(), base: "main".into(), label: "ready-to-merge".into(), build_branch: "b".into(), test_branch: "t".into(), land_branch: "l".into() };
    let set = Settings { checking_label: "checking".into(), ..Settings::default() };
    let surf = Surf { set, mem: surface::Memory { avg_run: Some(600), ..Default::default() }, mem_path: String::new(), io: gh::surface_io::Io::new(gh::Writer(gh::Reader::new(names, "t"))), write: false, label: "ready-to-merge".into(), ejections: Default::default(), taken: Vec::new(), err: String::new(), said: String::new(), report: Vec::new() };
    let hub = Seen::new(ready.iter().map(|n| crate::core::Pr { number: *n, head_sha: format!("h{n}") }).collect(), false);
    Queue { name: "o/r@main".into(), repo: Repo { name: "o/r".into(), base: Some("main".into()) }, hub: Box::new(hub), state, path: String::new(), last: String::new(), tidy_err: String::new(), log: None, log_err: String::new(), surf: Some(surf), conflicts: None, lands: None, auto: None, panics: Default::default(), saved_at: 0 }
}

use gh::transport::{Outcome, Reply, Wire};
use std::sync::{Arc, Mutex};

#[derive(Clone, Default)]
struct App {
    writes: Arc<Mutex<Vec<(String, serde_json::Value)>>>,
    fail_once: bool,
}

impl Wire for App {
    fn call(&mut self, method: &str, path: &gh::wire::Path, body: Option<&serde_json::Value>, _: Option<&str>, _: Option<&str>) -> Outcome {
        self.writes.lock().unwrap().push((format!("{method} {}", path.as_str()), body.unwrap().clone()));
        let status = if std::mem::take(&mut self.fail_once) { 422 } else { 200 };
        Outcome::Sent(Reply { status, text: r#"{"id":77}"#.into(), heads: Default::default() })
    }
}

fn app_queue(ready: &[u64], app: &App) -> Queue {
    let mut q = dry_queue(ready, State::default());
    let sf = q.surf.as_mut().unwrap();
    sf.write = true;
    sf.set = Settings { check_run: true, status_comments: StatusComments::None, queued_label: String::new(), dequeued_label: String::new(), ..Settings::default() };
    let names = gh::Names { repo: "o/r".into(), base: "main".into(), label: sf.label.clone(), build_branch: "b".into(), test_branch: "t".into(), land_branch: "l".into() };
    sf.io = gh::surface_io::Io::new(gh::Writer(gh::Reader::over(names, Box::new(app.clone()), 1)));
    q
}

#[test]
fn a_missing_labels_failed_check_keeps_the_queue_open_until_retry() {
    let app = App { fail_once: true, ..App::default() };
    let mut q = app_queue(&[], &app);
    q.hub = Box::new(Seen::new(Vec::new(), true));
    q.surf.as_mut().unwrap().mem.prs.insert(4, surface::Applied { head: "h4".into(), check: Some(("h4".into(), 77)), ..Default::default() });
    let at = gh::labelled::MISSING_FOR;
    let pass = |q: &mut Queue, t| shown_by(q, &State::default(), &Ok(Did::Idle), t, &base_limits());
    pass(&mut q, at);
    let mem = &mut q.surf.as_mut().unwrap().mem;
    *mem = serde_json::from_str(&serde_json::to_string(mem).unwrap()).unwrap();
    let retry = mem.prs[&4].retry_at;
    assert_eq!(retry, at + 60);
    assert!(busy(&q));
    pass(&mut q, retry - 1);
    assert_eq!(app.writes.lock().unwrap().len(), 1);
    pass(&mut q, retry);
    assert!(!busy(&q));
    pass(&mut q, retry + 1);
    let writes = app.writes.lock().unwrap();
    assert_eq!(writes.len(), 2);
    for (path, body) in writes.iter() {
        assert_eq!(path, "PATCH /repos/o/r/check-runs/77");
        assert!(body["output"]["summary"].as_str().unwrap().contains("no longer exists"));
    }
}

#[test]
fn a_pause_writes_status_check_labels_and_comment_on_the_same_five_each_pass() {
    let app = App::default();
    let mut q = app_queue(&[], &app);
    let sf = q.surf.as_mut().unwrap();
    sf.set.status_comments = StatusComments::All;
    sf.set.queued_label = "queued".into();
    let ready: Vec<_> = (1..=10).map(|number| core::Pr { number, head_sha: format!("h{number}") }).collect();
    for p in &ready {
        sf.mem.prs.insert(p.number, surface::Applied { head: p.head_sha.clone(), comment_id: Some(p.number), ..Default::default() });
    }
    let hub = Seen::new(ready, false);
    hub.4.store(6, std::sync::atomic::Ordering::SeqCst);
    let statuses = hub.5.clone();
    q.hub = Box::new(hub);
    let lim = Limits { told: 5, ..base_limits() };
    let mut rounds = Vec::new();
    for t in 1..=2 {
        q.state.begin_pass();
        run_tick_at_c(&mut q, &lim, t);
        let mut sent = [Vec::new(), Vec::new(), Vec::new(), Vec::new()];
        sent[0].extend(statuses.lock().unwrap().drain(..).map(|(n, _)| n));
        for (path, body) in app.writes.lock().unwrap().drain(..) {
            if path.ends_with("/check-runs") {
                let head = body["head_sha"].as_str().unwrap();
                if head != "b" {
                    sent[1].push(head[1..].parse().unwrap());
                }
            } else if path.ends_with("/labels") {
                sent[2].push(path.split('/').nth_back(1).unwrap().parse().unwrap());
            } else {
                assert!(path.starts_with("PATCH /repos/o/r/issues/comments/"));
                sent[3].push(path.rsplit('/').next().unwrap().parse().unwrap());
            }
        }
        rounds.push(sent);
    }
    for (i, sent) in rounds.iter().enumerate().rev() {
        let expected: Vec<_> = (1..=5).map(|n| n + 5 * i as u64).collect();
        assert_eq!(sent.iter().flatten().copied().collect::<std::collections::BTreeSet<_>>().len(), 5, "{sent:?}");
        for kind in sent {
            assert_eq!(kind, &expected);
        }
    }
}

#[test]
fn a_check_spends_the_last_slot_before_failing_notices() {
    let app = App::default();
    let mut q = app_queue(&[1], &app);
    let lim = Limits { told: 1, ..base_limits() };
    shown_by(&mut q, &State::default(), &Ok(Did::Idle), 1, &lim);
    assert_eq!(app.writes.lock().unwrap().len(), 1);
    assert_eq!(q.state.telling.left, 0);
}

#[test]
fn a_deferred_outcome_survives_a_restart_and_keeps_its_reason() {
    let app = App::default();
    let mut q = app_queue(&[], &app);
    let lim = Limits { told: 1, ..base_limits() };
    let sf = q.surf.as_mut().unwrap();
    for n in 1..=2 {
        sf.mem.prs.insert(n, surface::Applied { head: format!("h{n}"), ..Default::default() });
        sf.ejections.lock().unwrap().push((n, format!("conflict on {n}")));
    }
    for t in 1..=2 {
        shown_by(&mut q, &State::default(), &Ok(Did::Idle), t, &lim);
        let mem = &mut q.surf.as_mut().unwrap().mem;
        *mem = serde_json::from_str(&serde_json::to_string(mem).unwrap()).unwrap();
        let writes = app.writes.lock().unwrap();
        assert_eq!(writes.len(), t as usize);
        assert!(writes.last().unwrap().1["output"]["summary"].as_str().unwrap().contains(&format!("conflict on {t}")));
        assert_eq!(busy(&q), t == 1);
    }
}

/// A batch started at 0 with a limit of 3600 s; a good pass at 60; then a pass that ends before
/// any step (`how`), then nothing until 7000, when the read works again. The queue could not
/// look in between, so the stretch is blind: the batch is not ejected for the time it was away.
fn passes_that_never_reach_a_step(how: &str) -> Result<Did, String> {
    let lim = Limits { batch_max: 2, timeout_secs: 3600, ..base_limits() };
    let build = core::Build { base_sha: "b".into(), tip: "tip".into(), prs: vec![1], heads: vec!["h1".into()], started: 0, ..core::Build::default() };
    let mut q = dry_queue(&[1], State { cur: Some(build), ..State::default() });
    let mode = std::sync::Arc::new(std::sync::atomic::AtomicU8::new(0));
    q.hub = Box::new(Seen(vec![crate::core::Pr { number: 1, head_sha: "h1".into() }], false, false, Default::default(), mode.clone(), Default::default()));
    let shared = gh::labelled::Shared::default();
    let mut queues: BTreeMap<String, Queue> = BTreeMap::new();
    queues.insert("k".into(), q);
    let pass = |queues: &mut BTreeMap<String, Queue>, t: u64, m: u8, skip_tick: bool| {
        start_pass(&shared, queues);
        mode.store(m, std::sync::atomic::Ordering::SeqCst);
        let q = queues.get_mut("k").unwrap();
        if !skip_tick {
            run_tick_at_c(q, &lim, t);
        }
    };
    pass(&mut queues, 60, 0, false);
    assert!(queues["k"].state.looked.0, "a good step looked");
    match how {
        "hold" => pass(&mut queues, 3000, 0, true),
        "unread list" => pass(&mut queues, 3000, 1, false),
        "panic" => pass(&mut queues, 3000, 2, false),
        _ => unreachable!(),
    }
    assert!(!queues["k"].state.looked.0, "{how}: nothing looked in that pass");
    start_pass(&shared, &mut queues);
    mode.store(0, std::sync::atomic::Ordering::SeqCst);
    let q = queues.get_mut("k").unwrap();
    let ready = q.hub.ready().unwrap();
    q.hub.stepping(7000);
    core::step(&mut q.state, q.hub.as_mut(), &lim, 7000, &ready)
}

thread_local! {
    /// How many writes were tried against the refusing hub of the tests.
    static ATTEMPTS: std::cell::Cell<u32> = const { std::cell::Cell::new(0) };
}

type Told = std::sync::Arc<std::sync::Mutex<Vec<(u64, String)>>>;
type Mode = std::sync::Arc<std::sync::atomic::AtomicU8>;

fn failing_rig(members: &[u64], state: Option<State>) -> (BTreeMap<String, Queue>, Mode, Told, gh::labelled::Shared) {
    let heads: Vec<String> = members.iter().map(|n| format!("h{n}")).collect();
    let build = core::Build { base_sha: "b".into(), tip: "tip".into(), prs: members.to_vec(), heads, started: 0, ..core::Build::default() };
    let st = state.unwrap_or(State { cur: (!members.is_empty()).then_some(build), ..State::default() });
    let mut q = dry_queue(members, st);
    let (mode, told): (Mode, Told) = (Default::default(), Default::default());
    q.hub = Box::new(Seen(vec![], false, false, Default::default(), mode.clone(), told.clone()));
    let mut queues: BTreeMap<String, Queue> = BTreeMap::new();
    queues.insert("k".into(), q);
    (queues, mode, told, Default::default())
}

fn failing_pass(rig: &mut (BTreeMap<String, Queue>, Mode, Told, gh::labelled::Shared), t: u64, mode: u8, run: bool) {
    let lim = Limits { batch_max: 30, timeout_secs: 100_000, ..base_limits() };
    start_pass(&rig.3, &mut rig.0);
    rig.1.store(mode, std::sync::atomic::Ordering::SeqCst);
    if run {
        run_tick_at_c(rig.0.get_mut("k").unwrap(), &lim, t);
    }
}

#[test]
fn failing_notices_give_the_oldest_and_newest_members_the_first_two_slots() {
    use crate::core::failing::{TELL_AFTER_SECS, TELL_AFTER_STEPS};
    let mut rig = failing_rig(&[], None);
    let lim = Limits { batch_max: 3, told: 2, ..base_limits() };
    for t in 1..=3 {
        let ready = (1..=t).map(|number| core::Pr { number, head_sha: format!("h{number}") }).collect();
        rig.0.get_mut("k").unwrap().hub = Box::new(Seen(ready, false, false, Default::default(), rig.1.clone(), rig.2.clone()));
        failing_pass(&mut rig, t, 6, true);
    }
    failing_pass(&mut rig, 4, 0, true);
    assert_eq!(rig.0["k"].state.cur.as_ref().unwrap().prs, [1, 2, 3]);
    rig.2.lock().unwrap().clear();
    rig.1.store(1, std::sync::atomic::Ordering::SeqCst);
    for i in 0..TELL_AFTER_STEPS {
        start_pass(&rig.3, &mut rig.0);
        let t = 5 + TELL_AFTER_SECS * u64::from(i) / u64::from(TELL_AFTER_STEPS - 1);
        run_tick_at_c(rig.0.get_mut("k").unwrap(), &lim, t);
    }
    let told = rig.2.clone();
    let sent = || told.lock().unwrap().iter().map(|(n, _)| *n).collect::<Vec<_>>();
    assert_eq!(sent(), [1, 3]);
    failing_pass(&mut rig, 6 + TELL_AFTER_SECS, 1, true);
    assert_eq!(sent(), [1, 3, 2]);
}

/// What a member's commit status says: short, fixed, and whole after GitHub's cut.
fn status_of(kind: core::failing::Kind) -> String {
    // The rigs show nothing, so the status says what to do itself.
    core::failing::status_words(kind, core::failing::Details::Nowhere).to_string()
}

#[test]
fn the_status_points_only_to_where_the_whole_words_are_written() {
    use crate::core::failing::Details::*;
    let mut s = Settings::default();
    assert_eq!(pass::details_of(Some((true, &s, false))), Comment);
    s.status_comments = StatusComments::Outcomes;
    assert_eq!(pass::details_of(Some((true, &s, false))), CheckRun, "the comment is not written for this stage");
    assert_eq!(pass::details_of(Some((true, &s, true))), Nowhere, "check runs were refused");
    s.check_run = false;
    assert_eq!(pass::details_of(Some((true, &s, false))), Nowhere);
    let d = Settings::default();
    assert_eq!(pass::details_of(Some((false, &d, false))), Nowhere, "a dry run writes nothing");
    assert_eq!(pass::details_of(None), Nowhere, "show_state = false");
}

#[test]
fn passes_that_tried_nothing_are_not_failing_time() {
    // The reviewer's sequence: a step fails at 1000; the limit holds the whole pass (no tick),
    // a pass panics, and a tick the limit stops counts for nothing; one more failure at 4700.
    for held in ["no tick", "panic", "stopped"] {
        let mut rig = failing_rig(&[1, 2], None);
        failing_pass(&mut rig, 1000, 1, true);
        for t in (1100..4600).step_by(500) {
            match held {
                "no tick" => failing_pass(&mut rig, t, 0, false),
                "panic" => failing_pass(&mut rig, t, 2, true),
                _ => failing_pass(&mut rig, t, 3, true),
            }
        }
        failing_pass(&mut rig, 4700, 1, true);
        let r = queue_report(&rig.0["k"]);
        assert_eq!((r["error_secs"].as_u64(), r["error_steps"].as_u64()), (Some(0), Some(2)), "{held}: the 3700 s between the two failures were not tried: {r}");
        assert!(rig.2.lock().unwrap().is_empty(), "{held}: nobody is told for a wait");
    }
}

#[test]
fn an_hour_between_two_tried_failures_is_not_enough_without_the_steps_in_between() {
    let mut rig = failing_rig(&[1, 2], None);
    failing_pass(&mut rig, 1000, 1, true);
    failing_pass(&mut rig, 1000 + core::failing::TELL_AFTER_SECS, 1, true);
    let r = queue_report(&rig.0["k"]);
    assert_eq!((r["error_secs"].as_u64(), r["error_steps"].as_u64()), (Some(3600), Some(2)));
    assert!(rig.2.lock().unwrap().is_empty(), "two steps are no run: {} are needed", core::failing::TELL_AFTER_STEPS);
}

#[test]
fn a_real_hour_of_tried_failures_tells_each_member_once_whatever_the_error_says() {
    let mut rig = failing_rig(&[1, 2], None);
    // 70 tried failures a minute apart, the error text different every pass.
    for i in 0..70u64 {
        failing_pass(&mut rig, 1000 + i * 60, 10 + (i % 200) as u8, true);
        if i * 60 < 3600 {
            assert!(rig.2.lock().unwrap().is_empty(), "not before the hour (pass {i})");
        }
    }
    let said = rig.2.lock().unwrap().clone();
    assert_eq!(said.len(), 2, "each of the two members once, though the error changed every pass: {said:?}");
    assert!(said.iter().all(|(_, w)| *w == status_of(core::failing::Kind::Other) && w.chars().count() <= core::failing::STATUS_MAX), "{said:?}");
    let mut who: Vec<u64> = said.iter().map(|(n, _)| *n).collect();
    who.sort();
    assert_eq!(who, [1, 2]);
    // Success ends the run.
    failing_pass(&mut rig, 9000, 0, true);
    assert!(queue_report(&rig.0["k"])["error"].is_null());
}

#[test]
fn the_members_are_told_what_to_do_for_their_kind_of_error_and_nobody_is_told_of_a_label_that_is_gone() {
    let mut rig = failing_rig(&[1, 2], None);
    for i in 0..70u64 {
        failing_pass(&mut rig, 1000 + i * 60, 4, true);
    }
    let told = rig.2.lock().unwrap().clone();
    assert_eq!(told.len(), 2);
    assert!(told.iter().all(|(_, w)| *w == status_of(core::failing::Kind::Unreachable) && w.chars().count() <= core::failing::STATUS_MAX), "what a member's status says, whole: {told:?}");
    // The whole words, with what to do, are in the queue's comment and the check run's summary.
    let q = &rig.0["k"];
    let (said, cause) = q.state.failing.as_ref().unwrap().said.clone().unwrap();
    let words = core::failing::members_words(&said, &cause);
    let stage = surface::Stage::Failing(words.clone());
    let v = surface::view(&Default::default(), "ready-to-merge", 1, &stage);
    for text in [&v.comment, &v.check.summary] {
        assert!(text.contains("GitHub answers 404 for o/r") && text.contains("check its access to that repository"), "{text}");
    }
    // The label gone is a person's decision (doctor warns): there is no member to tell and nothing is marked told.
    let mut gone = failing_rig(&[1, 2], None);
    for i in 0..70u64 {
        failing_pass(&mut gone, 1000 + i * 60, 5, true);
    }
    assert!(gone.2.lock().unwrap().is_empty(), "no member is told of a label that does not exist");
    let f = gone.0["k"].state.failing.clone().unwrap();
    assert!(f.due() && f.told.is_empty() && f.said.is_none(), "{f:?}");
}

#[test]
fn a_member_is_counted_told_only_when_the_write_worked() {
    let mut rig = failing_rig(&[1, 2], None);
    for i in 0..70u64 {
        failing_pass(&mut rig, 1000 + i * 60, 99, true);
    }
    let f = rig.0["k"].state.failing.clone().unwrap();
    assert!(f.due() && f.told.is_empty() && rig.2.lock().unwrap().is_empty(), "GitHub refused every write: nobody was told: {f:?}");
    failing_pass(&mut rig, 6000, 10, true);
    assert_eq!(rig.0["k"].state.failing.clone().unwrap().told.len(), 2, "the next pass tells them");
    assert_eq!(rig.2.lock().unwrap().len(), 2);
}

#[test]
fn a_refused_write_is_tried_with_a_growing_wait_and_given_up_not_at_every_step() {
    let attempts = || ATTEMPTS.with(|c| c.get());
    // Three held pull requests over 100 steps of 20 s, every write refused with a 403: one
    // request (2 with the head lookup) per wait for the repository, not 3 per step.
    let before = attempts();
    let mut rig = failing_rig(&[1, 2, 3], None);
    rig.1.store(99, std::sync::atomic::Ordering::SeqCst);
    let prs: Vec<core::Pr> = (1..=3).map(|n| core::Pr { number: n, head_sha: format!("h{n}") }).collect();
    for i in 0..100u64 {
        let q = rig.0.get_mut("k").unwrap();
        q.state.at = core::Clock(1000 + i * 20);
        q.state.telling.left = prs.len();
        for p in &prs {
            assert!(!core::tell(&mut q.state, q.hub.as_mut(), p, "held: for a reason"));
        }
    }
    let n = attempts() - before;
    let s = &rig.0["k"].state;
    assert!(n <= 12, "300 tellings refused made {n} attempts (it was 300)");
    assert!(s.write_block.as_ref().is_some_and(|b| b.status == 403), "{:?}", s.write_block);
    assert!(core::cannot_write(s).unwrap().starts_with("403 "), "{:?}", core::cannot_write(s));
    assert_eq!(queue_report(&rig.0["k"])["cannot_write"].as_str().map(|w| w.starts_with("403")), Some(true));
    // A write that works ends the block and tells (a pull request given up on stays untold for that head).
    assert!(s.tell_gave_up >= 1);
    rig.1.store(0, std::sync::atomic::Ordering::SeqCst);
    let q = rig.0.get_mut("k").unwrap();
    q.state.at = core::Clock(1000 + 100 * 20 + 4000);
    q.state.telling.left = 1;
    let fresh = core::Pr { number: 9, head_sha: "h9".into() };
    assert!(core::tell(&mut q.state, q.hub.as_mut(), &fresh, "held: for a reason"));
    assert!(q.state.write_block.is_none(), "{:?}", q.state.write_block);
}

#[test]
fn a_telling_refused_for_another_reason_is_counted_after_a_fixed_number_and_then_waits_an_hour() {
    let mut rig = failing_rig(&[1], None);
    rig.1.store(98, std::sync::atomic::Ordering::SeqCst);
    let before = ATTEMPTS.with(|c| c.get());
    let p = core::Pr { number: 1, head_sha: "h1".into() };
    let q = rig.0.get_mut("k").unwrap();
    for i in 0..200u64 {
        q.state.at = core::Clock(1000 + i * 60);
        q.state.telling.left = 1;
        assert!(!core::tell(&mut q.state, q.hub.as_mut(), &p, "why"));
    }
    // 200 minutes: the fixed number of tries in the first half hour, then one an hour.
    let n = ATTEMPTS.with(|c| c.get()) - before;
    assert!((core::TELL_GIVE_UP + 2..=core::TELL_GIVE_UP + 4).contains(&n), "{n} tries in 200 minutes");
    assert_eq!(q.state.tell_gave_up, 1, "counted once");
    assert!(q.state.write_block.is_none(), "a 422 is about the pull request, not a refusal to write to the repository");
}

#[test]
fn a_held_pull_request_whose_telling_has_not_got_through_is_shown_as_held_not_as_queued() {
    let mut rig = failing_rig(&[], None);
    rig.1.store(99, std::sync::atomic::Ordering::SeqCst);
    let q = rig.0.get_mut("k").unwrap();
    let p = core::Pr { number: 4, head_sha: "h4".into() };
    q.state.at = core::Clock(1000);
    core::begin_tellings(&mut q.state, 1000, &[4].into_iter().collect());
    q.state.telling.left = 1;
    assert!(!core::tell(&mut q.state, q.hub.as_mut(), &p, "review required"));
    assert!(q.state.shown.is_empty(), "nothing was written");
    let held = pass::held_view(&q.state);
    let (nums, bis, pend) = (vec![4u64], Default::default(), Default::default());
    let snap = surface::Snapshot { ready: &nums, builds: Vec::new(), pending: &pend, held: &held, failing: None, hold: None, yielded: &Default::default(), ahead_failed: &Default::default(), refusal: None, bisecting: &bis, avg_run: None, batch_max: 2, now: 1000 };
    match surface::stage(&snap, 4) {
        Some(surface::Stage::Held(why)) => assert!(why.starts_with("review required") && why.contains("not yet written to the pull request"), "{why}"),
        other => panic!("shown as {other:?}"),
    }
}

#[test]
fn more_refused_members_than_one_pass_tells_do_not_starve_the_rest() {
    let members: Vec<u64> = (1..=25).collect();
    let mut rig = failing_rig(&members, None);
    for i in 0..70u64 {
        failing_pass(&mut rig, 1000 + i * 60, if i < 61 { 10 } else { 98 }, true);
    }
    // From the hour on, the first twenty are refused and the last five are not.
    let who: std::collections::BTreeSet<u64> = rig.2.lock().unwrap().iter().map(|(n, _)| *n).collect();
    assert!((21..=25).all(|n| who.contains(&n)), "the five that could be told were: {who:?}");
}

#[test]
fn the_count_of_panicked_passes_is_kept_in_status_json_so_a_restart_does_not_reset_it() {
    let dir = std::env::temp_dir().join(format!("merge-queue-panics-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let d = dir.to_str().unwrap().replace('\\', "/");
    assert_eq!(panics_from_status(&d, "o/r@main"), pass::Panics::default(), "no file: none");
    let mut rig = failing_rig(&[1], None);
    for i in 0..2u64 {
        failing_pass(&mut rig, 1000 + i * 20, 2, true);
    }
    let status = serde_json::json!({"ts": 1, "queues": [queue_report(&rig.0["k"])]});
    std::fs::write(format!("{d}/status.json"), status.to_string()).unwrap();
    // The queue of the rig is called `k`; a restarted process reads its own name's entry.
    let back = panics_from_status(&d, &rig.0["k"].name);
    assert_eq!(back.passes, 2, "{back:?}");
    assert!(back.said.contains("a bug in the read"), "{back:?}");
    assert_eq!(panics_from_status(&d, "o/other@main"), pass::Panics::default());
    // One more panic after the restart makes three, which is what doctor fails on.
    let mut again = failing_rig(&[1], None);
    again.0.get_mut("k").unwrap().panics = back;
    failing_pass(&mut again, 2000, 2, true);
    assert_eq!(queue_report(&again.0["k"])["panics"].as_u64(), Some(3));
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_queue_that_panics_every_pass_is_reported_after_three_and_one_good_pass_clears_it() {
    let mut rig = failing_rig(&[1], None);
    for (i, want) in [(0u64, 1u64), (1, 2), (2, 3), (3, 4)] {
        failing_pass(&mut rig, 1000 + i * 20, 2, true);
        let r = queue_report(&rig.0["k"]);
        assert_eq!(r["panics"].as_u64(), Some(want), "{r}");
        let said = r["panic"].as_str().unwrap();
        assert!(said.contains("a bug in the read") && said.contains("tests.rs:"), "the message and the place: {said}");
    }
    failing_pass(&mut rig, 1100, 0, true);
    let r = queue_report(&rig.0["k"]);
    assert!(r["panics"].as_u64() == Some(0) && r["panic"].is_null(), "{r}");
    // A pass that only waits (no tick) neither adds nor clears.
    failing_pass(&mut rig, 1120, 2, true);
    failing_pass(&mut rig, 1140, 0, false);
    assert_eq!(queue_report(&rig.0["k"])["panics"].as_u64(), Some(1));
}

#[test]
fn a_failing_queue_writes_its_saved_state_when_a_restart_needs_it_and_otherwise_once_a_minute() {
    let mut rig = failing_rig(&[1, 2], None);
    rig.0.get_mut("k").unwrap().path = String::new();
    let saves = || SAVES.with(|c| c.get());
    let before = saves();
    for i in 0..200u64 {
        failing_pass(&mut rig, 1000 + i * 20, 1, true);
    }
    let n = saves() - before;
    let f = rig.0["k"].state.failing.clone().unwrap();
    assert!(f.due() && f.told.len() == 2, "the run is due and told by now: {f:?}");
    assert!(n <= 4000 / 60 + 6, "200 passes of 20 s wrote the state {n} times");
    assert!(n >= 3, "the start of the run, its becoming due and the telling are each written at once: {n}");
    // Within a minute of the last write, with nothing a restart needs: nothing is written.
    failing_pass(&mut rig, 5000, 1, true);
    failing_pass(&mut rig, 5060, 1, true);
    let (after, at) = (saves(), rig.0["k"].saved_at);
    for t in [at + 20, at + 40] {
        failing_pass(&mut rig, t, 1, true);
    }
    assert_eq!(saves(), after, "two more passes inside the minute after the write at {at}");
    failing_pass(&mut rig, at + 60, 1, true);
    assert_eq!(saves(), after + 1, "a minute later the counters are written");
}

#[test]
fn the_state_of_a_lost_repository_comes_back_only_to_the_repository_it_was_of_and_not_over_a_newer_state() {
    let dir = std::env::temp_dir().join(format!("merge-queue-back-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("o_r@main.json").to_str().unwrap().replace('\\', "/");
    let lost = format!("{path}.lost");
    let (mine, other) = ("N_1 2026-01-01T00:00:00Z", "N_2 2026-06-01T00:00:00Z");
    let state = |id: Option<&str>| serde_json::to_string(&State { repo_id: id.map(str::to_string), ..State::default() }).unwrap();
    let exists = |p: &str| std::path::Path::new(p).exists();
    assert!(take_back_lost("o/r@main", &path, Some(mine)).is_none(), "nothing aside: nothing said");
    // The same repository: taken back, in one line.
    std::fs::write(&lost, state(Some(mine))).unwrap();
    let said = take_back_lost("o/r@main", &path, Some(mine)).expect("one line");
    assert!(said.contains("taken back") && exists(&path) && !exists(&lost), "{said}");
    // Another repository took the name: left where it is, and said so.
    std::fs::remove_file(&path).unwrap();
    std::fs::write(&lost, state(Some(other))).unwrap();
    let said = take_back_lost("o/r@main", &path, Some(mine)).expect("one line");
    assert!(said.contains("left where it is") && said.contains("another repository") && !exists(&path) && exists(&lost), "{said}");
    // The repository's identity cannot be read now: nothing is taken back.
    assert!(take_back_lost("o/r@main", &path, None).unwrap().contains("cannot be read") && !exists(&path));
    // A state without an id (an older file): back when it is younger than a day, not when older.
    std::fs::write(&lost, "{}").unwrap();
    assert!(take_back_lost("o/r@main", &path, Some(mine)).unwrap().contains("taken back"));
    std::fs::remove_file(&path).unwrap();
    std::fs::write(&lost, "{}").unwrap();
    std::fs::File::options().write(true).open(&lost).unwrap().set_modified(std::time::SystemTime::now() - std::time::Duration::from_secs(2 * 86_400)).unwrap();
    let said = take_back_lost("o/r@main", &path, Some(mine)).unwrap();
    assert!(said.contains("older than a day") && !exists(&path) && exists(&lost), "{said}");
    // A newer state exists: the aside one stays, untouched, and nothing is said.
    std::fs::write(&path, state(Some(mine))).unwrap();
    assert!(take_back_lost("o/r@main", &path, Some(mine)).is_none() && exists(&lost));
    // A live state of another repository is set aside and the queue starts clean.
    let live: State = serde_json::from_str(&state(Some(other))).unwrap();
    let said = set_aside_if_another("o/r@main", &path, &live, Some(mine)).unwrap();
    assert!(said.contains("set aside") && !exists(&path) && exists(&format!("{path}.other")), "{said}");
    assert!(set_aside_if_another("o/r@main", &path, &live, Some(other)).is_none());
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn the_run_and_who_was_told_survive_a_restart() {
    let mut rig = failing_rig(&[1, 2], None);
    for i in 0..70u64 {
        failing_pass(&mut rig, 1000 + i * 60, 1, true);
    }
    assert_eq!(rig.2.lock().unwrap().len(), 2);
    let saved = serde_json::to_string(&rig.0["k"].state).unwrap();
    let mut again = failing_rig(&[1, 2], Some(serde_json::from_str(&saved).unwrap()));
    failing_pass(&mut again, 6000, 1, true);
    failing_pass(&mut again, 6060, 1, true);
    let r = queue_report(&again.0["k"]);
    assert!(r["error_secs"].as_u64().unwrap() >= 3600 && r["error_since"].as_u64() == Some(1000), "the hour is not forgotten: {r}");
    assert!(again.2.lock().unwrap().is_empty(), "and nobody is told again");
}

#[test]
fn a_batch_larger_than_the_telling_a_pass_is_told_in_later_passes_and_an_idle_queue_tells_nobody() {
    let members: Vec<u64> = (1..=25).collect();
    let mut rig = failing_rig(&members, None);
    for i in 0..70u64 {
        failing_pass(&mut rig, 1000 + i * 60, 10 + i as u8, true);
    }
    let mut who: Vec<u64> = rig.2.lock().unwrap().iter().map(|(n, _)| *n).collect();
    who.sort();
    assert_eq!(who, members, "all 25, each once");
    let words: std::collections::BTreeSet<String> = rig.2.lock().unwrap().iter().map(|(_, w)| w.clone()).collect();
    assert_eq!(words.len(), 1, "the same words for the later members, though the error changed: {words:?}");
    let mut idle = failing_rig(&[], None);
    for i in 0..70u64 {
        failing_pass(&mut idle, 1000 + i * 60, 1, true);
    }
    let f = idle.0["k"].state.failing.clone().unwrap();
    assert!(f.due() && f.told.is_empty() && f.said.is_none(), "nobody to tell: nothing is marked told");
    assert!(idle.2.lock().unwrap().is_empty());
}

#[test]
fn a_pass_that_ends_before_any_step_is_not_a_look_whatever_ended_it() {
    for how in ["hold", "unread list", "panic"] {
        let did = passes_that_never_reach_a_step(how);
        assert!(matches!(did, Ok(Did::Waiting(_))), "{how}: the first good look after a stretch it could not look is a look, not a verdict: {did:?}");
    }
}


#[test]
fn a_lost_state_older_than_a_day_is_not_taken_back_even_when_exactly_a_day_old() {
    assert!(lost_state_is_ours("{}", Some("N_1"), 86_399).is_ok());
    let said = lost_state_is_ours("{}", Some("N_1"), 86_400).unwrap_err();
    assert!(said.contains("older than a day"), "{said}");
}
